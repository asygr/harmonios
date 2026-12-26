//! AOT Shared-`__TEXT` / Per-Process Private-`__DATA` binary rewriter & auditor.
//!
//! In single-host VPM mode on 39-bit ARM64 hosts (512 GiB VA), mapping a full
//! ~6.5 GiB `dyld_shared_cache` view per virtual process caps concurrency at
//! ~55-62 processes and ~50k VMAs. Because ~5.5 GiB of that span is immutable
//! `__TEXT` / `__TEXT_STUBS` / `__OBJC_RO` / `__LINKEDIT`, rewriting `ADRP`
//! instructions that target private `__DATA`/`__DATA_DIRTY`/`__AUTH` (and
//! non-shareable `__DATA_CONST`/`__AUTH_CONST`) to add a per-process
//! `data_delta` (read from the active virtual thread's TLS slot `[x18, #0xff0]`)
//! allows all virtual processes to share ONE `__TEXT` mapping while keeping
//! only a compact ~554-606 MiB private data slice per process.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default `x18` TSD offset for `data_delta` on HarmonyOS / Linux ARM64 VPM
/// (TSD slot 510, 8-byte aligned, safely inside `PTHREAD_KEYS_MAX = 512` on
/// main, workqueue, and dynamic pthreads).
pub const DEFAULT_OHOS_X18_DATA_DELTA_OFFSET: u16 = 0x0ff0;

/// Maximum branch distance for ARM64 unconditional `B` instructions (±128 MiB).
/// Real iOS 27.3 `__TEXT` subcaches are 124.02–125.27 MiB, so using the full
/// hardware range lets instructions at offset 0 of a subcache reach the
/// trailing intra-cluster VA gap cleanly.
pub const DEFAULT_STUB_MAX_BRANCH_DIST: u64 = 128 * 1024 * 1024 - 4;

/// Apple ARM64 `dyld_shared_cache` page size (16 KiB).
pub const CACHE_PAGE_SIZE: u64 = 0x4000;

/// Where the AOT stub reads the active virtual process's signed 64-bit
/// `data_delta = private_data_base - nominal_data_base`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedTextTlsSource {
    /// HarmonyOS / Linux ARM64 VPM: `x18` holds the active Darwin TSD base and
    /// `offset` (8-byte aligned, <= 32760) holds `data_delta`. (6 insns / 24 B)
    X18Offset(u16),
    /// macOS ARM64 host experiment: `tpidrro_el0 & ~7` holds pthread TSD slots
    /// and `slot` (0..4095) is the `pthread_key_t` holding `data_delta`.
    /// (8 insns / 32 B)
    AppleTpidrroSlot(u16),
}

/// Stub codegen mode controlling scratch register spill and TLS lookup overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedTextStubMode {
    /// Spills and restores `x16`/`x17` on the stack (`str`/`ldr`). 100% ABI-safe
    /// even if a compiler allocated `x16`/`x17` as a live GPR across `ADRP`.
    SafeSpill,
    /// Uses AAPCS64 intra-procedure scratch (`x16`/`x17`) directly without stack
    /// memory traffic: 4 insns (16 B) on OHOS/Linux, 6 insns (24 B) on macOS.
    FastScratch,
    /// Reads `data_delta` directly from a dedicated reserved register (e.g. x27)
    /// with zero memory loads and zero scratch registers: 3 insns (12 B).
    DedicatedReg(u8),
}

impl SharedTextStubMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "safe" | "safe_spill" => Some(Self::SafeSpill),
            "fast" | "fast_scratch" => Some(Self::FastScratch),
            _ => s
                .strip_prefix("reg:")
                .and_then(|r| r.parse::<u8>().ok())
                .filter(|&r| r < 31)
                .map(Self::DedicatedReg),
        }
    }

    pub fn as_metadata_str(self) -> String {
        match self {
            Self::SafeSpill => "safe_spill".to_string(),
            Self::FastScratch => "fast_scratch".to_string(),
            Self::DedicatedReg(r) => format!("dedicated_reg:x{r}"),
        }
    }
}

impl SharedTextTlsSource {
    pub const fn stub_bytes(self) -> usize {
        self.stub_bytes_for_mode(SharedTextStubMode::SafeSpill)
    }

    pub const fn stub_bytes_for_mode(self, mode: SharedTextStubMode) -> usize {
        match mode {
            SharedTextStubMode::DedicatedReg(_) => 12,
            SharedTextStubMode::FastScratch => match self {
                Self::X18Offset(_) => 16,
                Self::AppleTpidrroSlot(_) => 24,
            },
            SharedTextStubMode::SafeSpill => match self {
                Self::X18Offset(_) => 24,
                Self::AppleTpidrroSlot(_) => 32,
            },
        }
    }
}

/// Segment / subcache mapping category in an iOS 27 `dyld_shared_cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheSegmentKind {
    Text,
    TextStubs,
    ObjcRo,
    Linkedit,
    DataConst,
    AuthConst,
    Data,
    DataDirty,
    Auth,
    Other,
}

impl CacheSegmentKind {
    pub fn from_segment_name(name: &str) -> Self {
        match name {
            "__TEXT" => Self::Text,
            "__TEXT_STUBS" => Self::TextStubs,
            "__OBJC_RO" => Self::ObjcRo,
            "__LINKEDIT" => Self::Linkedit,
            "__DATA_CONST" => Self::DataConst,
            "__AUTH_CONST" => Self::AuthConst,
            "__DATA" => Self::Data,
            "__DATA_DIRTY" => Self::DataDirty,
            "__AUTH" => Self::Auth,
            _ => Self::Other,
        }
    }

    /// Classify a `dyld_shared_cache` subcache mapping from its Mach-O VM
    /// `max_protection` (`1=R, 2=W, 4=X`) and `dyld_cache_mapping_and_slide_info`
    /// `flags` (`1=AUTH, 2=DIRTY, 4=CONST, 8=TEXT_STUBS, 32=RO_DATA,
    /// 64/128=CONST_TPRO_DATA`).
    pub fn from_mapping_flags(max_protection: u32, flags: u64) -> Self {
        if (max_protection & 4) != 0 {
            if (flags & 8) != 0 {
                Self::TextStubs
            } else {
                Self::Text
            }
        } else if (max_protection & 2) == 0 {
            if (flags & 32) != 0 {
                Self::ObjcRo
            } else {
                Self::Linkedit
            }
        } else {
            let is_auth = (flags & 1) != 0;
            let is_dirty = (flags & 2) != 0;
            let is_const = (flags & 4) != 0;
            // TPRO-protected const mappings (`flags & 0xc0`, e.g. dyld
            // `sMemoryManagerInitialized` / Allocator state) are mutated per
            // process at startup via `mprotect` / TPRO writes, so they MUST
            // live in per-process `PrivateData` rather than `ShareableDataConst`.
            let is_tpro = (flags & 0xc0) != 0;
            if is_tpro {
                return if is_auth { Self::Auth } else { Self::Data };
            }
            match (is_const, is_auth, is_dirty) {
                (true, true, _) => Self::AuthConst,
                (true, false, _) => Self::DataConst,
                (false, true, _) => Self::Auth,
                (false, false, true) => Self::DataDirty,
                (false, false, false) => Self::Data,
            }
        }
    }

    pub const fn is_always_shared(self) -> bool {
        matches!(self, Self::Text | Self::TextStubs | Self::ObjcRo | Self::Linkedit)
    }

    pub const fn is_const_data(self) -> bool {
        matches!(self, Self::DataConst | Self::AuthConst)
    }

    pub const fn is_mutable_private(self) -> bool {
        matches!(self, Self::Data | Self::DataDirty | Self::Auth)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::TextStubs => "text_stubs",
            Self::ObjcRo => "objc_ro",
            Self::Linkedit => "linkedit",
            Self::DataConst => "data_const",
            Self::AuthConst => "auth_const",
            Self::Data => "data",
            Self::DataDirty => "data_dirty",
            Self::Auth => "auth",
            Self::Other => "other",
        }
    }
}

/// Input span describing a cache segment or mapping in absolute virtual address space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSegmentSpan {
    pub start: u64,
    pub end: u64,
    pub kind: CacheSegmentKind,
}

/// A per-process private data range expressed in cache-relative offsets
/// `[start, end)` from `globalTextBase`, mapped into a contiguous private slot
/// at `compactOffset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivateDataRange {
    pub start: u64,
    pub end: u64,
    pub compact_offset: u64,
    pub kind: String,
}

/// A read-only `__DATA_CONST` / `__AUTH_CONST` range proven to contain only
/// zero-rebase or `SharedText`-targeting pointers, expressed in cache-relative
/// offsets `[start, end)` from `globalTextBase`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareableDataConstRange {
    pub start: u64,
    pub end: u64,
    pub kind: String,
}

/// Descriptor for an emitted Shared-TEXT ADRP stub chunk in `libhm_ioscache.so`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StubChunkDescriptor {
    pub cache_offset: u64,
    pub size: u64,
    pub stub_count: usize,
}

/// Multi-segment Shared-TEXT vs Private-DATA domain layout for an iOS 27
/// `dyld_shared_cache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTextDomainLayout {
    pub global_text_base: u64,
    pub nominal_data_base: u64,
    pub private_data_span: u64,
    /// Absolute VA `[start, end)` ranges for always-shared segments
    /// (`__TEXT`, `__TEXT_STUBS`, `__OBJC_RO`, `__LINKEDIT`).
    pub shared_text_ranges: Vec<(u64, u64)>,
    /// Cache-relative `[start, end)` ranges of pure-shareable `__DATA_CONST` /
    /// `__AUTH_CONST` pages.
    pub shareable_data_const_ranges: Vec<ShareableDataConstRange>,
    /// Cache-relative `[start, end)` ranges of per-process private data
    /// (`__DATA`, `__DATA_DIRTY`, `__AUTH`, and non-shareable `__DATA_CONST` /
    /// `__AUTH_CONST`), compacted into `[0, private_data_span)`.
    pub private_data_ranges: Vec<PrivateDataRange>,
    /// Absolute VA `[start, end)` ranges of ALL `__DATA_CONST` / `__AUTH_CONST`
    /// spans (used by Swift metadata auditor to distinguish GOT / const-mirror
    /// references from mutable `__DATA` / `__AUTH` references).
    pub all_data_const_va_ranges: Vec<(u64, u64)>,
    /// Absolute VA `[start, end)` ranges of mutable `__DATA` / `__DATA_DIRTY` /
    /// `__AUTH` segments.
    pub mutable_data_va_ranges: Vec<(u64, u64)>,
}

impl SharedTextDomainLayout {
    /// Classify all segments/mappings of an iOS 27 `dyld_shared_cache` into
    /// `SharedText`, `ShareableDataConst`, and compacted `PrivateData` domains.
    ///
    /// `data_const_rebases` supplies `(location_va, target_va)` entries for
    /// pointers residing inside `__DATA_CONST` / `__AUTH_CONST` mappings. Each
    /// `page_size` (16 KiB) page of `__DATA_CONST` / `__AUTH_CONST` is marked
    /// shareable if every rebase on that page targets an always-shared segment
    /// (or if the page has zero rebases).
    pub fn build_from_segments(
        global_text_base: u64,
        segments: &[CacheSegmentSpan],
        data_const_rebases: &[(u64, u64)],
        page_size: u64,
    ) -> Self {
        let page = page_size.max(0x1000);
        let mut shared_text_ranges: Vec<(u64, u64)> = Vec::new();
        let mut all_data_const_va_ranges: Vec<(u64, u64)> = Vec::new();
        let mut mutable_data_va_ranges: Vec<(u64, u64)> = Vec::new();
        let mut raw_private: Vec<(u64, u64, CacheSegmentKind)> = Vec::new();
        let mut raw_shareable: Vec<(u64, u64, CacheSegmentKind)> = Vec::new();

        for seg in segments {
            if seg.end <= seg.start {
                continue;
            }
            if seg.kind.is_always_shared() {
                shared_text_ranges.push((seg.start, seg.end));
            } else if seg.kind.is_const_data() {
                all_data_const_va_ranges.push((seg.start, seg.end));
            } else if seg.kind.is_mutable_private() {
                mutable_data_va_ranges.push((seg.start, seg.end));
                if seg.start >= global_text_base {
                    raw_private.push((
                        seg.start - global_text_base,
                        seg.end - global_text_base,
                        seg.kind,
                    ));
                }
            }
        }
        shared_text_ranges = merge_va_ranges(shared_text_ranges);
        all_data_const_va_ranges = merge_va_ranges(all_data_const_va_ranges);
        mutable_data_va_ranges = merge_va_ranges(mutable_data_va_ranges);

        // Fixed-point classification of __DATA_CONST / __AUTH_CONST pages.
        // A page is private iff it has a rebase targeting mutable private data,
        // an external address, or (transitively) another private __DATA_CONST
        // page. Pages that only reference SharedText or other shareable
        // __DATA_CONST pages (including mutual cycles of ObjC/Swift constant
        // descriptors) remain globally shareable and require zero ADRP stubs.
        let mut private_pages: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        let mut worklist: Vec<u64> = Vec::new();
        let mut rev_deps: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for &(loc_va, tgt_va) in data_const_rebases {
            if !range_contains(&all_data_const_va_ranges, loc_va) {
                continue;
            }
            let src_page = loc_va & !(page - 1);
            if range_contains(&shared_text_ranges, tgt_va) {
                continue;
            }
            if range_contains(&all_data_const_va_ranges, tgt_va) {
                let tgt_page = tgt_va & !(page - 1);
                if tgt_page != src_page {
                    rev_deps.entry(tgt_page).or_default().push(src_page);
                }
            } else if private_pages.insert(src_page) {
                worklist.push(src_page);
            }
        }
        while let Some(priv_page) = worklist.pop() {
            if let Some(dependents) = rev_deps.get(&priv_page) {
                for &dep_page in dependents {
                    if private_pages.insert(dep_page) {
                        worklist.push(dep_page);
                    }
                }
            }
        }

        // Classify each __DATA_CONST / __AUTH_CONST span at segment granularity:
        // keeping a segment contiguous in `private_data_ranges` whenever any
        // page in it holds a private pointer avoids 16 KiB Swiss-cheese holes
        // inside multi-page sections (like __objc_selrefs / __objc_classlist)
        // that must remain contiguous in compact private VA space.
        for seg in segments {
            if seg.end <= seg.start || !seg.kind.is_const_data() || seg.start < global_text_base {
                continue;
            }
            let mut has_private = false;
            let mut cursor = seg.start;
            while cursor < seg.end {
                let page_va = cursor & !(page - 1);
                if private_pages.contains(&page_va) {
                    has_private = true;
                    break;
                }
                cursor = (cursor + page).min(seg.end);
            }
            let rel_s = seg.start - global_text_base;
            let rel_e = seg.end - global_text_base;
            if has_private {
                raw_private.push((rel_s, rel_e, seg.kind));
            } else {
                raw_shareable.push((rel_s, rel_e, seg.kind));
            }
        }

        // Coalesce adjacent same-kind shareable ranges.
        raw_shareable.sort_by_key(|&(s, e, k)| (s, e, k));
        let mut shareable_data_const_ranges: Vec<ShareableDataConstRange> = Vec::new();
        for (s, e, kind) in raw_shareable {
            let kind_str = kind.as_str();
            if let Some(last) = shareable_data_const_ranges.last_mut() {
                if s <= last.end && last.kind == kind_str {
                    last.end = last.end.max(e);
                    continue;
                }
            }
            shareable_data_const_ranges.push(ShareableDataConstRange {
                start: s,
                end: e,
                kind: kind_str.to_string(),
            });
        }

        // Coalesce adjacent same-kind private ranges and assign contiguous compactOffset.
        raw_private.sort_by_key(|&(s, e, k)| (s, e, k));
        let mut coalesced_private: Vec<(u64, u64, CacheSegmentKind)> = Vec::new();
        for (s, e, kind) in raw_private {
            if let Some(last) = coalesced_private.last_mut() {
                if s <= last.1 && last.2 == kind {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            coalesced_private.push((s, e, kind));
        }

        let mut compact_cursor = 0u64;
        let mut private_data_ranges: Vec<PrivateDataRange> =
            Vec::with_capacity(coalesced_private.len());
        for (s, e, kind) in coalesced_private {
            let len = e - s;
            let aligned_len = (len + page - 1) & !(page - 1);
            private_data_ranges.push(PrivateDataRange {
                start: s,
                end: e,
                compact_offset: compact_cursor,
                kind: kind.as_str().to_string(),
            });
            compact_cursor += aligned_len;
        }

        // Anchor nominal_data_base at the first private range's VA so stub ADRP
        // offsets stay well within +-4 GiB of all __TEXT subcaches.
        let nominal_data_base = private_data_ranges
            .first()
            .map(|r| global_text_base + r.start)
            .unwrap_or(global_text_base);

        Self {
            global_text_base,
            nominal_data_base,
            private_data_span: compact_cursor,
            shared_text_ranges,
            shareable_data_const_ranges,
            private_data_ranges,
            all_data_const_va_ranges,
            mutable_data_va_ranges,
        }
    }

    /// Classify an absolute VA target into `SharedText` (including pure-shareable
    /// `__DATA_CONST`/`__AUTH_CONST`), `PrivateData`, or `External`.
    pub fn classify_target(&self, raw_target_va: u64) -> RelocationDomain {
        if range_contains(&self.shared_text_ranges, raw_target_va) {
            return RelocationDomain::SharedText;
        }
        if raw_target_va >= self.global_text_base {
            let rel = raw_target_va - self.global_text_base;
            if self
                .shareable_data_const_ranges
                .iter()
                .any(|r| rel >= r.start && rel < r.end)
            {
                return RelocationDomain::SharedText;
            }
            if self
                .private_data_ranges
                .iter()
                .any(|r| rel >= r.start && rel < r.end)
            {
                return RelocationDomain::PrivateData;
            }
        }
        RelocationDomain::External
    }

    /// Resolve an absolute VA inside `PrivateData` to its compacted nominal VA
    /// (`nominal_data_base + compact_offset + in_range_offset`).
    ///
    /// At runtime, adding `data_delta = private_data_base - nominal_data_base`
    /// to this compacted nominal VA produces the exact address in the process's
    /// compact private data slot (`private_data_base + compact_offset + in_range_offset`).
    pub fn remap_private_target(&self, raw_target_va: u64) -> Option<u64> {
        let rel = raw_target_va.checked_sub(self.global_text_base)?;
        let idx = self
            .private_data_ranges
            .partition_point(|r| r.end <= rel);
        let r = self.private_data_ranges.get(idx)?;
        if rel >= r.start && rel < r.end {
            Some(self.nominal_data_base + r.compact_offset + (rel - r.start))
        } else {
            None
        }
    }

    /// Resolve a cache-relative offset inside `PrivateData` to its `compact_offset`.
    pub fn resolve_private_compact_offset(&self, cache_rel_offset: u64) -> Option<u64> {
        let idx = self
            .private_data_ranges
            .partition_point(|r| r.end <= cache_rel_offset);
        let r = self.private_data_ranges.get(idx)?;
        if cache_rel_offset >= r.start && cache_rel_offset < r.end {
            Some(r.compact_offset + (cache_rel_offset - r.start))
        } else {
            None
        }
    }

    /// Return absolute VA ranges for all private data spans.
    pub fn private_data_va_ranges(&self) -> Vec<(u64, u64)> {
        self.private_data_ranges
            .iter()
            .map(|r| (self.global_text_base + r.start, self.global_text_base + r.end))
            .collect()
    }
}

fn merge_va_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

/// Determine whether a read-only `__DATA_CONST` segment can stay in the
/// globally shared mapping (zero per-process copy, zero ADRP rewrites).
/// A `__DATA_CONST` segment is shareable when every rebase target inside it
/// resolves to `SharedText` (never pointing into per-process mutable `__DATA`).
pub fn is_data_const_shareable(
    data_const_range: (u64, u64),
    rebases_in_data_const: &[u64],
    text_ranges: &[(u64, u64)],
    mutable_data_ranges: &[(u64, u64)],
) -> bool {
    let _ = data_const_range;
    rebases_in_data_const.iter().all(|&target| {
        classify_relocation_target(target, text_ranges, mutable_data_ranges)
            == RelocationDomain::SharedText
    })
}

/// Static audit report for a `__TEXT` code section prior to Shared-TEXT AOT.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedTextAudit {
    pub total_instructions: usize,
    pub adrp_text_kept: usize,
    pub adrp_data_hits: usize,
    pub adr_data_hits: usize,
    pub ldr_literal_data_hits: usize,
    pub estimated_stub_bytes_ohos: usize,
    pub estimated_stub_bytes_macos: usize,
}

/// Audit statistics for ObjC `__objc_methlist` 32-bit relative method lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjcMethlistAudit {
    pub method_lists: usize,
    pub relative_method_lists: usize,
    pub direct_selector_lists: usize,
    pub pointer_method_lists: usize,
    pub total_methods: usize,
    pub intra_shared_text_refs: usize,
    pub cross_domain_private_refs: usize,
    pub external_refs: usize,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub sample_private_refs: Vec<u64>,
}

impl ObjcMethlistAudit {
    pub fn merge_from(&mut self, other: &Self) {
        self.method_lists += other.method_lists;
        self.relative_method_lists += other.relative_method_lists;
        self.direct_selector_lists += other.direct_selector_lists;
        self.pointer_method_lists += other.pointer_method_lists;
        self.total_methods += other.total_methods;
        self.intra_shared_text_refs += other.intra_shared_text_refs;
        self.cross_domain_private_refs += other.cross_domain_private_refs;
        self.external_refs += other.external_refs;
        for &s in &other.sample_private_refs {
            if self.sample_private_refs.len() < 16 {
                self.sample_private_refs.push(s);
            }
        }
    }
}

/// Audit statistics for Swift `__swift5_*` 32-bit relative pointers and
/// `RelativeIndirectablePointer` GOT references.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwiftRelativeAudit {
    pub sections_audited: usize,
    pub total_relative_pointers: usize,
    pub intra_shared_text_refs: usize,
    pub got_data_const_refs: usize,
    pub got_data_const_to_shared_text: usize,
    pub got_data_const_to_private_data: usize,
    pub cross_domain_private_refs: usize,
    pub external_refs: usize,
    pub requires_ro_const_mirror: bool,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub sample_private_refs: Vec<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub sample_got_refs: Vec<u64>,
}

impl SwiftRelativeAudit {
    pub fn merge_from(&mut self, other: &Self) {
        self.sections_audited += other.sections_audited;
        self.total_relative_pointers += other.total_relative_pointers;
        self.intra_shared_text_refs += other.intra_shared_text_refs;
        self.got_data_const_refs += other.got_data_const_refs;
        self.got_data_const_to_shared_text += other.got_data_const_to_shared_text;
        self.got_data_const_to_private_data += other.got_data_const_to_private_data;
        self.cross_domain_private_refs += other.cross_domain_private_refs;
        self.external_refs += other.external_refs;
        self.requires_ro_const_mirror |= other.requires_ro_const_mirror;
        for &s in &other.sample_private_refs {
            if self.sample_private_refs.len() < 16 {
                self.sample_private_refs.push(s);
            }
        }
        for &s in &other.sample_got_refs {
            if self.sample_got_refs.len() < 16 {
                self.sample_got_refs.push(s);
            }
        }
    }
}

/// Combined audit statistics emitted in `package.json`'s `sharedTextLayout.audit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedTextFullAudit {
    pub total_instructions: usize,
    pub adrp_text_kept: usize,
    pub adrp_data_rewritten: usize,
    pub adrp_data_skipped: usize,
    pub adr_data_hits: usize,
    pub ldr_literal_data_hits: usize,
    pub stub_bytes_total: usize,
    pub objc_methlist: ObjcMethlistAudit,
    pub swift_relative: SwiftRelativeAudit,
}

/// Full `sharedTextLayout` JSON metadata emitted in `package.json` when
/// `pack-cache --shared-text` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedTextLayoutMetadata {
    pub enabled: bool,
    pub version: u32,
    pub global_text_base: u64,
    pub nominal_data_base: u64,
    pub private_data_span: u64,
    pub tls_delta_x18_offset: u16,
    pub stub_mode: String,
    pub ro_const_mirror_required: bool,
    pub private_data_ranges: Vec<PrivateDataRange>,
    pub shareable_data_const_ranges: Vec<ShareableDataConstRange>,
    pub stub_chunks: Vec<StubChunkDescriptor>,
    pub audit: SharedTextFullAudit,
}

/// Result of in-place Shared-TEXT AOT rewriting on a `__TEXT` buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTextRewriteOutput {
    pub stub_bytes: Vec<u8>,
    pub rewritten_adrp_count: usize,
    pub kept_text_adrp_count: usize,
    pub cross_segment_adr_count: usize,
    pub cross_segment_ldr_literal_count: usize,
}

/// Result of chunked in-place Shared-TEXT AOT rewriting on a `__TEXT` slice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedTextChunkedRewriteStats {
    pub total_instructions: usize,
    pub rewritten_adrp_count: usize,
    pub skipped_adrp_count: usize,
    pub kept_text_adrp_count: usize,
    pub cross_segment_adr_count: usize,
    pub cross_segment_ldr_literal_count: usize,
}

/// Classification of pointer rebase targets when `__TEXT` is shared globally
/// and `__DATA` is instantiated per virtual process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelocationDomain {
    SharedText,
    PrivateData,
    External,
}

#[inline]
fn range_contains(ranges: &[(u64, u64)], addr: u64) -> bool {
    ranges.iter().any(|&(start, end)| addr >= start && addr < end)
}

/// Decode an ARM64 `ADRP Xd, #imm` instruction, returning `(rd, target_page)`.
#[inline]
pub fn decode_adrp(pc: u64, word: u32) -> Option<(u8, u64)> {
    if (word & 0x9f00_0000) != 0x9000_0000 {
        return None;
    }
    let rd = (word & 0x1f) as u8;
    let immlo = ((word >> 29) & 0x3) as i64;
    let immhi = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 13) as i64;
    let imm21 = (immhi << 2) | immlo;
    let target_page = (pc & !0xfff).checked_add_signed(imm21 << 12)?;
    Some((rd, target_page))
}

/// Decode an ARM64 `ADR Xd, #imm` instruction, returning `(rd, target_addr)`.
#[inline]
pub fn decode_adr(pc: u64, word: u32) -> Option<(u8, u64)> {
    if (word & 0x9f00_0000) != 0x1000_0000 {
        return None;
    }
    let rd = (word & 0x1f) as u8;
    let immlo = ((word >> 29) & 0x3) as i64;
    let immhi = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 13) as i64;
    let imm21 = (immhi << 2) | immlo;
    let target = pc.checked_add_signed(imm21)?;
    Some((rd, target))
}

/// Decode an ARM64 PC-relative literal load (`LDR Wt/Xt/St/Dt/Qt/SW, #imm`).
#[inline]
pub fn decode_ldr_literal(pc: u64, word: u32) -> Option<u64> {
    if word & 0x3b00_0000 != 0x1800_0000 || word & 0xc400_0000 == 0xc400_0000 {
        return None;
    }
    let displacement = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 11) as i64;
    pc.checked_add_signed(displacement)
}

/// Encode an ARM64 `ADRP Xd, #target_page` relative to `pc`.
#[inline]
pub fn encode_adrp(rd: u8, pc: u64, target_page: u64) -> Option<u32> {
    if rd >= 31 {
        return None;
    }
    let pc_page = (pc & !0xfff) as i128;
    let tgt_page = (target_page & !0xfff) as i128;
    let page_delta = (tgt_page - pc_page) >> 12;
    if !(-(1i128 << 20)..(1i128 << 20)).contains(&page_delta) {
        return None;
    }
    let immlo = (page_delta & 0x3) as u32;
    let immhi = ((page_delta >> 2) & 0x7ffff) as u32;
    Some(0x9000_0000 | (immlo << 29) | (immhi << 5) | (rd as u32))
}

/// Encode an ARM64 unconditional `B #to_pc` relative to `from_pc`.
#[inline]
pub fn encode_b(from_pc: u64, to_pc: u64) -> Option<u32> {
    let delta = (to_pc as i128) - (from_pc as i128);
    if delta & 3 != 0 || !(-(128 * 1024 * 1024)..=(128 * 1024 * 1024 - 4)).contains(&delta) {
        return None;
    }
    let imm26 = ((delta >> 2) as u32) & 0x03ff_ffff;
    Some(0x1400_0000 | imm26)
}

/// Encode an ARM64 branch-with-link `BL #to_pc` relative to `from_pc`.
#[inline]
pub fn encode_bl(from_pc: u64, to_pc: u64) -> Option<u32> {
    let delta = (to_pc as i128) - (from_pc as i128);
    if delta & 3 != 0 || !(-(128 * 1024 * 1024)..=(128 * 1024 * 1024 - 4)).contains(&delta) {
        return None;
    }
    let imm26 = ((delta >> 2) as u32) & 0x03ff_ffff;
    Some(0x9400_0000 | imm26)
}

/// Decode the signed instruction-index target of a PC-relative branch
/// (`B`, `B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`).
/// Returns `Some((is_conditional, target_insn_idx))`.
#[inline]
fn decode_local_branch(insn_idx: usize, w: u32) -> Option<(bool, isize)> {
    // Unconditional B imm26: 000101 imm26
    if (w & 0xfc00_0000) == 0x1400_0000 {
        let imm26 = (((w & 0x03ff_ffff) as i32) << 6) >> 6;
        return Some((false, insn_idx as isize + imm26 as isize));
    }
    // B.cond imm19: 01010100 imm19 0 cond
    if (w & 0xff00_0010) == 0x5400_0000 {
        let imm19 = ((((w >> 5) & 0x7ffff) as i32) << 13) >> 13;
        return Some((true, insn_idx as isize + imm19 as isize));
    }
    // CBZ / CBNZ imm19: x011010x imm19 Rt
    if (w & 0x7e00_0000) == 0x3400_0000 {
        let imm19 = ((((w >> 5) & 0x7ffff) as i32) << 13) >> 13;
        return Some((true, insn_idx as isize + imm19 as isize));
    }
    // TBZ / TBNZ imm14: x011011x b40 imm14 Rt
    if (w & 0x7e00_0000) == 0x3600_0000 {
        let imm14 = ((((w >> 5) & 0x3fff) as i32) << 18) >> 18;
        return Some((true, insn_idx as isize + imm14 as isize));
    }
    None
}

/// Sound CFG forward liveness proof: returns `true` iff along EVERY execution
/// path starting at `idx + 1` (within a local 2048-instruction window), `x30`
/// (LR) is unconditionally overwritten (`BL`, `BLR Xn (n!=30)`, `LDP X29, X30`,
/// or `LDR X30`) before any instruction that reads `x30`, returns (`RET*`),
/// branches indirectly (`BR`), or exits the window.
///
/// Zero heuristics, zero heap allocation, 100% sound for leaf functions,
/// shrink-wrapped functions, tail-calls, and early returns.
fn is_x30_dead_after_adrp(text_bytes: &[u8], idx: usize) -> bool {
    let insn_count = text_bytes.len() / 4;
    if idx + 1 >= insn_count {
        return false;
    }
    // Local window: [win_lo, win_hi) of up to 2048 instructions around `idx`.
    let win_lo = idx.saturating_sub(256);
    let win_hi = insn_count.min(win_lo + 2048);
    let mut visited = [0u64; 32];
    let mut stack = [0usize; 128];
    let mut sp = 0usize;
    let push = |p: usize,
                visited: &mut [u64; 32],
                stack: &mut [usize; 128],
                sp: &mut usize|
     -> bool {
        if p < win_lo || p >= win_hi {
            return false;
        }
        let rel = p - win_lo;
        let word_i = rel >> 6;
        let bit = 1u64 << (rel & 63);
        if (visited[word_i] & bit) != 0 {
            return true;
        }
        if *sp >= stack.len() {
            return false;
        }
        visited[word_i] |= bit;
        stack[*sp] = p;
        *sp += 1;
        true
    };

    if !push(idx + 1, &mut visited, &mut stack, &mut sp) {
        return false;
    }

    let mut steps = 0usize;
    while sp > 0 {
        sp -= 1;
        let mut p = stack[sp];
        loop {
            steps += 1;
            if steps > 1024 {
                return false;
            }
            let off = p * 4;
            let w = u32::from_le_bytes([
                text_bytes[off],
                text_bytes[off + 1],
                text_bytes[off + 2],
                text_bytes[off + 3],
            ]);
            // NOP
            if w == 0xd503_201f {
                p += 1;
                if p >= win_hi {
                    return false;
                }
                let rel = p - win_lo;
                if (visited[rel >> 6] & (1u64 << (rel & 63))) != 0 {
                    break;
                }
                visited[rel >> 6] |= 1u64 << (rel & 63);
                continue;
            }
            // Unconditional BL imm26: unconditionally overwrites x30 without reading it.
            if (w & 0xfc00_0000) == 0x9400_0000 {
                break;
            }
            // BLR Xn (n != 30): unconditionally overwrites x30 without reading it.
            if (w & 0xffff_fc1f) == 0xd63f_0000 {
                if ((w >> 5) & 0x1f) != 30 {
                    break;
                }
                return false;
            }
            // LDP X29, X30, [SP/X29, #imm] (signed-offset or post-index): unconditionally overwrites x30.
            if (w & 0xfe40_7fff) == 0xa840_7bfd || (w & 0xfe40_7fff) == 0xa840_7bbd {
                break;
            }
            // LDR X30, [SP, #imm] (unsigned-offset or post-index): unconditionally overwrites x30.
            if (w & 0xffc0_03ff) == 0xf940_03fe || (w & 0xffe0_0fff) == 0xf840_07fe {
                break;
            }
            // Local PC-relative branch (`B`, `B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`).
            if let Some((is_cond, target)) = decode_local_branch(p, w) {
                if is_cond && (w & 0x7e00_0000) == 0x3400_0000 && (w & 0x1f) == 30 {
                    return false;
                }
                if is_cond && (w & 0x7e00_0000) == 0x3600_0000 && (w & 0x1f) == 30 {
                    return false;
                }
                if target < 0 || !push(target as usize, &mut visited, &mut stack, &mut sp) {
                    return false;
                }
                if is_cond {
                    if !push(p + 1, &mut visited, &mut stack, &mut sp) {
                        return false;
                    }
                }
                break;
            }
            // Any other branch, exception, or system instruction (RET, RETAB, BR, SVC, etc.):
            // conservatively fail.
            let op0 = (w >> 25) & 0xf;
            if (op0 & 0xe) == 0xa {
                return false;
            }
            // Check if this instruction may read or write x30.
            // ADRP / ADR (op0 = 100x, bit 28 = 1, bits 27:24 = 0000): only Rd (bits 4:0) is a register.
            let is_adr_adrp = (w & 0x1f00_0000) == 0x1000_0000;
            // MOVZ / MOVN / MOVK: only Rd (bits 4:0) is a register.
            let is_mov_wide = (w & 0x1f80_0000) == 0x1280_0000;
            let rt = w & 0x1f;
            if rt == 30 {
                return false;
            }
            if !is_adr_adrp && !is_mov_wide {
                let rn = (w >> 5) & 0x1f;
                if rn == 30 {
                    return false;
                }
                // Only check Rm (bits 20:16) for instructions that actually encode Rm:
                // - Data Processing (Register): op0 = x101 (bits 27:25 = 101)
                // - Load/Store register-offset / atomic: (w & 0x3b20_0000) == 0x3820_0000
                let has_rm = (op0 & 0x7) == 0x5 || (w & 0x3b20_0000) == 0x3820_0000;
                if has_rm && ((w >> 16) & 0x1f) == 30 {
                    return false;
                }
                let is_pair = (w & 0x3a00_0000) == 0x2800_0000;
                let is_dp3 = (w & 0x1f00_0000) == 0x1b00_0000;
                if (is_pair || is_dp3) && ((w >> 10) & 0x1f) == 30 {
                    return false;
                }
            }
            p += 1;
            if p >= win_hi {
                return false;
            }
            let rel = p - win_lo;
            if (visited[rel >> 6] & (1u64 << (rel & 63))) != 0 {
                break;
            }
            visited[rel >> 6] |= 1u64 << (rel & 63);
        }
    }
    true
}

fn validate_tls_source(tls_source: SharedTextTlsSource) -> Result<(u32, bool), String> {
    match tls_source {
        SharedTextTlsSource::X18Offset(off) => {
            if off & 7 != 0 || off > 32760 {
                return Err(format!(
                    "shared_text_aot: invalid x18 offset {off} (must be 8-byte aligned <= 32760)"
                ));
            }
            Ok(((off / 8) as u32, false))
        }
        SharedTextTlsSource::AppleTpidrroSlot(slot) => {
            if slot >= 4096 {
                return Err(format!(
                    "shared_text_aot: invalid tpidrro slot {slot} (must be < 4096)"
                ));
            }
            Ok((slot as u32, true))
        }
    }
}

fn emit_adrp_stub_words(
    buf: &mut Vec<u8>,
    site_pc: u64,
    stub_pc: u64,
    rd: u8,
    target_page: u64,
    tls_slot_imm: u32,
    is_macos: bool,
    stub_mode: SharedTextStubMode,
) -> Result<u32, String> {
    let tmp: u32 = if rd == 17 { 16 } else { 17 };
    let rd32 = rd as u32;
    let site_b = encode_b(site_pc, stub_pc).ok_or_else(|| {
        format!("shared_text_aot: stub at {stub_pc:#x} out of +-128MiB range from {site_pc:#x}")
    })?;
    let start_len = buf.len();
    let emit = |b: &mut Vec<u8>, insn: u32| b.extend_from_slice(&insn.to_le_bytes());

    match stub_mode {
        SharedTextStubMode::DedicatedReg(delta_reg) => {
            if delta_reg >= 31 || delta_reg == rd {
                return Err(format!(
                    "shared_text_aot: invalid DedicatedReg x{delta_reg} for ADRP x{rd}"
                ));
            }
            let stub_adrp = encode_adrp(rd, stub_pc, target_page).ok_or_else(|| {
                format!(
                    "shared_text_aot: target page {target_page:#x} out of +-4GiB range from stub {stub_pc:#x}"
                )
            })?;
            let add_xd_delta = 0x8b00_0000 | ((delta_reg as u32) << 16) | (rd32 << 5) | rd32;
            emit(buf, stub_adrp);
            emit(buf, add_xd_delta);
        }
        SharedTextStubMode::SafeSpill | SharedTextStubMode::FastScratch => {
            let spill = stub_mode == SharedTextStubMode::SafeSpill;
            let adrp_pc = if spill { stub_pc + 4 } else { stub_pc };
            let stub_adrp = encode_adrp(rd, adrp_pc, target_page).ok_or_else(|| {
                format!(
                    "shared_text_aot: target page {target_page:#x} out of +-4GiB range from stub {stub_pc:#x}"
                )
            })?;
            let str_tmp = 0xf81f_0fe0 | tmp;
            let add_xd_tmp = 0x8b00_0000 | (tmp << 16) | (rd32 << 5) | rd32;
            let ldr_tmp = 0xf841_07e0 | tmp;
            if spill {
                emit(buf, str_tmp);
            }
            emit(buf, stub_adrp);
            if is_macos {
                emit(buf, 0xd53b_d060 | tmp);
                emit(buf, 0x927d_f000 | (tmp << 5) | tmp);
                emit(
                    buf,
                    0xf940_0000 | (tls_slot_imm << 10) | (tmp << 5) | tmp,
                );
            } else {
                emit(
                    buf,
                    0xf940_0000 | (tls_slot_imm << 10) | (18 << 5) | tmp,
                );
            }
            emit(buf, add_xd_tmp);
            if spill {
                emit(buf, ldr_tmp);
            }
        }
    }
    let ret_pc = stub_pc + (buf.len() - start_len) as u64;
    let ret_b = encode_b(ret_pc, site_pc + 4).ok_or_else(|| {
        format!(
            "shared_text_aot: return branch from {ret_pc:#x} to {:#x} out of range",
            site_pc + 4
        )
    })?;
    emit(buf, ret_b);
    Ok(site_b)
}

/// A single RX stub chunk placed in an intra-cache VA gap within ±128 MiB of
/// its calling `__TEXT` subcache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTextStubChunk {
    pub vmaddr: u64,
    pub bytes: Vec<u8>,
    pub next_offset: usize,
    pub stub_count: usize,
    pub bl_helper_vas: [u64; 30],
    pub relptr_helper_vas: [u64; 30],
}

impl SharedTextStubChunk {
    fn new(
        vmaddr: u64,
        size: usize,
        tls_slot_imm: u32,
        is_macos: bool,
        stub_mode: SharedTextStubMode,
    ) -> Self {
        let mut bytes = vec![0u8; size];
        for chunk in bytes.chunks_exact_mut(4) {
            chunk.copy_from_slice(&0xd503_201fu32.to_le_bytes());
        }
        // Reserve the start of the chunk for 30 shared register-delta epilogue
        // helpers (`x0..x29`), allowing every `BL`-deduplicated ADRP stub to be
        // just 8 bytes (`ADRP X<rd>, target_page; B helper[rd]`) instead of 24B.
        let mut helpers = [0u64; 30];
        let mut cursor = 0usize;
        let emit = |buf: &mut [u8], pos: &mut usize, insn: u32| {
            buf[*pos..*pos + 4].copy_from_slice(&insn.to_le_bytes());
            *pos += 4;
        };
        for rd in 0..30u32 {
            helpers[rd as usize] = vmaddr + cursor as u64;
            match stub_mode {
                SharedTextStubMode::DedicatedReg(delta_reg) => {
                    let add_xd_delta =
                        0x8b00_0000 | ((delta_reg as u32) << 16) | (rd << 5) | rd;
                    emit(&mut bytes, &mut cursor, add_xd_delta);
                    emit(&mut bytes, &mut cursor, 0xd65f_03c0); // RET
                }
                SharedTextStubMode::SafeSpill | SharedTextStubMode::FastScratch => {
                    let spill = stub_mode == SharedTextStubMode::SafeSpill;
                    let tmp: u32 = if rd == 17 { 16 } else { 17 };
                    if spill {
                        emit(&mut bytes, &mut cursor, 0xf81f_0fe0 | tmp); // STR Xtmp, [SP, #-16]!
                    }
                    if is_macos {
                        emit(&mut bytes, &mut cursor, 0xd53b_d060 | tmp);
                        emit(&mut bytes, &mut cursor, 0x927d_f000 | (tmp << 5) | tmp);
                        emit(
                            &mut bytes,
                            &mut cursor,
                            0xf940_0000 | (tls_slot_imm << 10) | (tmp << 5) | tmp,
                        );
                    } else {
                        emit(
                            &mut bytes,
                            &mut cursor,
                            0xf940_0240 | (tls_slot_imm << 10) | tmp,
                        ); // LDR Xtmp, [X18, #off]
                    }
                    emit(
                        &mut bytes,
                        &mut cursor,
                        0x8b00_0000 | (tmp << 16) | (rd << 5) | rd,
                    ); // ADD Xrd, Xrd, Xtmp
                    if spill {
                        emit(&mut bytes, &mut cursor, 0xf841_07e0 | tmp); // LDR Xtmp, [SP], #16
                    }
                    emit(&mut bytes, &mut cursor, 0xd65f_03c0); // RET
                }
            }
        }
        Self {
            vmaddr,
            bytes,
            next_offset: cursor,
            stub_count: 0,
            bl_helper_vas: helpers,
            relptr_helper_vas: [0u64; 30],
        }
    }

    /// Lazily emit a register-preserving RelativeDirectPointer normalizer helper
    /// for `X<rd>` in this chunk.
    ///
    /// Fast path (when `X<rd>` is outside `[firstPrivateNominal, lastPrivateNominal)`):
    ///   saves `t1, t2, nzcv`, checks `(X<rd> - [x18, #0xfd8]) < [x18, #0xfe0]`,
    ///   restores `nzcv, t1, t2`, and executes `RET` (zero C calls).
    /// Slow path (when `X<rd>` lands in the nominal PrivateData span):
    ///   saves `x0..x15, x30, q0..q7`, calls `[x18, #0xff8](X<rd>, [x18, #0xfe8])`,
    ///   updates `X<rd>` with the returned compact private-slot pointer, restores
    ///   all other registers + `nzcv`, and executes `RET`.
    fn ensure_relptr_helper(&mut self, rd: u8) -> Option<u64> {
        if rd >= 30 || rd == 18 {
            return None;
        }
        let existing = self.relptr_helper_vas[rd as usize];
        if existing != 0 {
            return Some(existing);
        }
        const HELPER_BYTES: usize = 52 * 4; // 208 bytes (max 51 insns)
        if self.next_offset + HELPER_BYTES > self.bytes.len() {
            return None;
        }
        let helper_va = self.vmaddr + self.next_offset as u64;
        let mut cursor = self.next_offset;
        let emit = |buf: &mut [u8], cur: &mut usize, word: u32| {
            buf[*cur..*cur + 4].copy_from_slice(&word.to_le_bytes());
            *cur += 4;
        };
        let (t1, t2): (u32, u32) = if rd != 16 && rd != 17 { (16, 17) } else { (14, 15) };
        let r = rd as u32;

        // Fast-path prologue: save t1, t2, nzcv
        emit(&mut self.bytes, &mut cursor, 0xa9bf_03e0 | (t2 << 10) | t1); // STP Xt1, Xt2, [SP, #-16]!
        emit(&mut self.bytes, &mut cursor, 0xd53b_4200 | t1);              // MRS Xt1, NZCV
        emit(&mut self.bytes, &mut cursor, 0xf81f_0fe0 | t1);              // STR Xt1, [SP, #-16]!

        // Range check: (X<rd> - [x18, #0xfd8]) < [x18, #0xfe0]
        emit(&mut self.bytes, &mut cursor, 0xf947_ee40 | t1);              // LDR Xt1, [X18, #0xfd8]
        emit(&mut self.bytes, &mut cursor, 0xcb00_0000 | (t1 << 16) | (r << 5) | t1); // SUB Xt1, Xr, Xt1
        emit(&mut self.bytes, &mut cursor, 0xf947_f240 | t2);              // LDR Xt2, [X18, #0xfe0]
        emit(&mut self.bytes, &mut cursor, 0xeb00_001f | (t2 << 16) | (t1 << 5)); // CMP Xt1, Xt2
        emit(&mut self.bytes, &mut cursor, 0x5400_00a3);                   // B.LO +5 insns (.Lslow)

        // Fast-path epilogue (4 insns)
        emit(&mut self.bytes, &mut cursor, 0xf841_07e0 | t1);              // LDR Xt1, [SP], #16
        emit(&mut self.bytes, &mut cursor, 0xd51b_4200 | t1);              // MSR NZCV, Xt1
        emit(&mut self.bytes, &mut cursor, 0xa8c1_03e0 | (t2 << 10) | t1); // LDP Xt1, Xt2, [SP], #16
        emit(&mut self.bytes, &mut cursor, 0xd65f_03c0);                   // RET

        // .Lslow: save x0..x15, x30, q0..q7 (272 bytes)
        emit(&mut self.bytes, &mut cursor, 0xd104_43ff);                   // SUB SP, SP, #272
        for k in 0u32..8 {
            emit(
                &mut self.bytes,
                &mut cursor,
                0xa900_03e0 | ((2 * k) << 15) | ((2 * k + 1) << 10) | (2 * k),
            ); // STP X(2k), X(2k+1), [SP, #(16*k)]
        }
        emit(&mut self.bytes, &mut cursor, 0xf900_43fe);                   // STR X30, [SP, #128]
        if rd == 16 {
            emit(&mut self.bytes, &mut cursor, 0xf900_47f1);               // STR X17, [SP, #136]
        } else if rd == 17 {
            emit(&mut self.bytes, &mut cursor, 0xf900_47f0);               // STR X16, [SP, #136]
        }
        for k in 0u32..4 {
            emit(
                &mut self.bytes,
                &mut cursor,
                0xad00_03e0 | ((9 + 2 * k) << 15) | ((2 * k + 1) << 10) | (2 * k),
            ); // STP Q(2k), Q(2k+1), [SP, #(144 + 32*k)]
        }

        // Call hm_shared_text_translate_ptr(X<rd>, cache)
        emit(&mut self.bytes, &mut cursor, 0xaa00_03e0 | (r << 16));       // MOV X0, Xr
        emit(&mut self.bytes, &mut cursor, 0xf947_f641);                   // LDR X1, [X18, #0xfe8]
        emit(&mut self.bytes, &mut cursor, 0xf947_fe50);                   // LDR X16, [X18, #0xff8]
        emit(&mut self.bytes, &mut cursor, 0xd63f_0200);                   // BLR X16

        // Write translated result X0 into X<rd>
        if rd <= 15 {
            emit(&mut self.bytes, &mut cursor, 0xf900_03e0 | (r << 10));   // STR X0, [SP, #(rd*8)]
        } else {
            emit(&mut self.bytes, &mut cursor, 0xaa00_03e0 | r);           // MOV Xr, X0
        }

        // Restore q0..q7, x30, x0..x15, SP, nzcv, t1, t2, RET
        for k in 0u32..4 {
            emit(
                &mut self.bytes,
                &mut cursor,
                0xad40_03e0 | ((9 + 2 * k) << 15) | ((2 * k + 1) << 10) | (2 * k),
            ); // LDP Q(2k), Q(2k+1), [SP, #(144 + 32*k)]
        }
        emit(&mut self.bytes, &mut cursor, 0xf940_43fe);                   // LDR X30, [SP, #128]
        if rd == 16 {
            emit(&mut self.bytes, &mut cursor, 0xf940_47f1);               // LDR X17, [SP, #136]
        } else if rd == 17 {
            emit(&mut self.bytes, &mut cursor, 0xf940_47f0);               // LDR X16, [SP, #136]
        }
        for k in 0u32..8 {
            emit(
                &mut self.bytes,
                &mut cursor,
                0xa940_03e0 | ((2 * k) << 15) | ((2 * k + 1) << 10) | (2 * k),
            ); // LDP X(2k), X(2k+1), [SP, #(16*k)]
        }
        emit(&mut self.bytes, &mut cursor, 0x9104_43ff);                   // ADD SP, SP, #272
        emit(&mut self.bytes, &mut cursor, 0xf841_07e0 | t1);              // LDR Xt1, [SP], #16
        emit(&mut self.bytes, &mut cursor, 0xd51b_4200 | t1);              // MSR NZCV, Xt1
        emit(&mut self.bytes, &mut cursor, 0xa8c1_03e0 | (t2 << 10) | t1); // LDP Xt1, Xt2, [SP], #16
        emit(&mut self.bytes, &mut cursor, 0xd65f_03c0);                   // RET

        debug_assert!(cursor - self.next_offset <= HELPER_BYTES);
        self.next_offset = cursor;
        self.relptr_helper_vas[rd as usize] = helper_va;
        Some(helper_va)
    }
}

/// Chunked / per-subcache stub pool allocator that keeps every `ADRP` stub
/// within ARM64's ±128 MiB `B`-instruction range across multi-gigabyte iOS 27
/// `dyld_shared_cache` `__TEXT` regions.
#[derive(Debug, Clone)]
pub struct SharedTextStubPool {
    free_gaps: Vec<(u64, u64)>,
    chunks: Vec<SharedTextStubChunk>,
    /// Deduplication map `(rd, target_page) -> Vec<stub_pc>` for `BL`-callable
    /// `RET`-terminated stubs used at sites where `x30` is proven dead.
    bl_dedup: BTreeMap<(u8, u64), Vec<u64>>,
    bl_dedup_hits: usize,
    tls_source: SharedTextTlsSource,
    stub_mode: SharedTextStubMode,
    tls_slot_imm: u32,
    is_macos: bool,
    max_branch_dist: u64,
    max_chunks: usize,
}

impl SharedTextStubPool {
    /// Create a stub pool drawing RX chunks from `free_gaps` (absolute VA
    /// `[start, end)` intervals, 16 KiB aligned).
    pub fn new(
        free_gaps: Vec<(u64, u64)>,
        tls_source: SharedTextTlsSource,
        stub_mode: SharedTextStubMode,
        max_chunks: usize,
    ) -> Result<Self, String> {
        let (tls_slot_imm, is_macos) = validate_tls_source(tls_source)?;
        Ok(Self {
            free_gaps,
            chunks: Vec::new(),
            bl_dedup: BTreeMap::new(),
            bl_dedup_hits: 0,
            tls_source,
            stub_mode,
            tls_slot_imm,
            is_macos,
            max_branch_dist: DEFAULT_STUB_MAX_BRANCH_DIST,
            max_chunks,
        })
    }

    pub fn bl_dedup_hits(&self) -> usize {
        self.bl_dedup_hits
    }

    pub fn with_max_branch_dist(mut self, max_branch_dist: u64) -> Self {
        self.max_branch_dist = max_branch_dist.min(128 * 1024 * 1024 - 4);
        self
    }

    pub fn remaining_free_gaps(&self) -> &[(u64, u64)] {
        &self.free_gaps
    }

    pub fn chunks(&self) -> &[SharedTextStubChunk] {
        &self.chunks
    }

    pub fn into_chunks(self) -> Vec<SharedTextStubChunk> {
        self.chunks
    }

    pub fn total_stub_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.next_offset).sum()
    }

    pub fn reclaim_unused_chunk_tails(&mut self) -> bool {
        let mut reclaimed = false;
        for c in &mut self.chunks {
            let used_aligned = ((c.next_offset as u64)
                .saturating_add(CACHE_PAGE_SIZE - 1)
                & !(CACHE_PAGE_SIZE - 1))
                .max(CACHE_PAGE_SIZE) as usize;
            if used_aligned < c.bytes.len() {
                let tail_start = c.vmaddr + used_aligned as u64;
                let tail_end = c.vmaddr + c.bytes.len() as u64;
                c.bytes.truncate(used_aligned);
                self.free_gaps.push((tail_start, tail_end));
                reclaimed = true;
            }
        }
        if reclaimed {
            self.free_gaps.sort_unstable();
            let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.free_gaps.len());
            for (s, e) in self.free_gaps.drain(..) {
                if let Some(last) = merged.last_mut() {
                    if s <= last.1 {
                        last.1 = last.1.max(e);
                        continue;
                    }
                }
                merged.push((s, e));
            }
            self.free_gaps = merged;
        }
        reclaimed
    }

    fn alloc_chunk_near_once(&mut self, site_pc: u64, preferred_sizes: &[u64]) -> Option<usize> {
        let has_compact = preferred_sizes.iter().any(|&s| s <= 0x20_0000);
        for &sz in preferred_sizes {
            if has_compact && sz > 0x20_0000 {
                continue;
            }
            let mut best: Option<(usize, u64, u64)> = None;
            for (i, &(gs, ge)) in self.free_gaps.iter().enumerate() {
                if ge.saturating_sub(gs) < sz {
                    continue;
                }
                let cand = if site_pc < gs {
                    gs
                } else if site_pc >= ge {
                    ge - sz
                } else {
                    (site_pc & !(CACHE_PAGE_SIZE - 1)).clamp(gs, ge - sz)
                };
                let dist = cand
                    .abs_diff(site_pc)
                    .max((cand + sz - 4).abs_diff(site_pc));
                if dist <= self.max_branch_dist
                    && best.is_none_or(|(_, _, best_dist)| dist < best_dist)
                {
                    best = Some((i, cand, dist));
                }
            }
            if let Some((gap_i, chunk_va, _)) = best {
                let (gs, ge) = self.free_gaps.remove(gap_i);
                if chunk_va > gs {
                    self.free_gaps.push((gs, chunk_va));
                }
                if chunk_va + sz < ge {
                    self.free_gaps.push((chunk_va + sz, ge));
                }
                self.chunks.push(SharedTextStubChunk::new(
                    chunk_va,
                    sz as usize,
                    self.tls_slot_imm,
                    self.is_macos,
                    self.stub_mode,
                ));
                return Some(self.chunks.len() - 1);
            }
        }
        None
    }

    fn alloc_chunk_near(&mut self, site_pc: u64, preferred_sizes: &[u64]) -> Option<usize> {
        if self.chunks.len() >= self.max_chunks {
            return None;
        }
        if let Some(idx) = self.alloc_chunk_near_once(site_pc, preferred_sizes) {
            return Some(idx);
        }
        if self.reclaim_unused_chunk_tails() {
            return self.alloc_chunk_near_once(site_pc, preferred_sizes);
        }
        None
    }

    /// Allocate a stub within ±`max_branch_dist` of `site_pc` for `ADRP X<rd>, target_page`.
    pub fn alloc_adrp_stub(
        &mut self,
        site_pc: u64,
        rd: u8,
        target_page: u64,
    ) -> Result<(u32, u64), String> {
        let stub_sz = self.tls_source.stub_bytes_for_mode(self.stub_mode);
        let mut chunk_idx = self.chunks.iter().position(|c| {
            if c.next_offset + stub_sz > c.bytes.len() {
                return false;
            }
            let stub_pc = c.vmaddr + c.next_offset as u64;
            let ret_pc = stub_pc + (stub_sz as u64 - 4);
            stub_pc.abs_diff(site_pc) <= self.max_branch_dist
                && ret_pc.abs_diff(site_pc + 4) <= self.max_branch_dist
                && encode_b(site_pc, stub_pc).is_some()
                && encode_b(ret_pc, site_pc + 4).is_some()
        });
        if chunk_idx.is_none() {
            chunk_idx = self.alloc_chunk_near(
                site_pc,
                &[
                    0x100_0000, // 16 MiB
                    0x80_0000,  // 8 MiB
                    0x40_0000,  // 4 MiB
                    0x20_0000,  // 2 MiB
                    0x10_0000,  // 1 MiB
                    0x4_0000,   // 256 KiB
                    0x1_0000,   // 64 KiB
                    CACHE_PAGE_SIZE,
                ],
            );
        }
        let idx = chunk_idx.ok_or_else(|| {
            let total_gap_mb = self
                .free_gaps
                .iter()
                .map(|&(s, e)| e.saturating_sub(s))
                .sum::<u64>()
                >> 20;
            let used_stub_mb = self.total_stub_bytes() >> 20;
            let total_stubs: usize = self.chunks.iter().map(|c| c.stub_count).sum();
            format!(
                "shared_text_aot: no stub gap within +-{}MiB of {site_pc:#x} (chunks={}/{}, stubs={total_stubs}/{used_stub_mb}MB, blHits={}, gaps={}, gapMB={total_gap_mb})",
                self.max_branch_dist / (1024 * 1024),
                self.chunks.len(),
                self.max_chunks,
                self.bl_dedup_hits,
                self.free_gaps.len(),
            )
        })?;
        let chunk = &mut self.chunks[idx];
        let stub_pc = chunk.vmaddr + chunk.next_offset as u64;
        let mut tmp_buf = Vec::with_capacity(stub_sz);
        let site_b = emit_adrp_stub_words(
            &mut tmp_buf,
            site_pc,
            stub_pc,
            rd,
            target_page,
            self.tls_slot_imm,
            self.is_macos,
            self.stub_mode,
        )?;
        debug_assert_eq!(tmp_buf.len(), stub_sz);
        let slot = chunk.next_offset;
        chunk.bytes[slot..slot + stub_sz].copy_from_slice(&tmp_buf);
        chunk.next_offset += stub_sz;
        chunk.stub_count += 1;
        Ok((site_b, stub_pc))
    }

    /// Allocate or reuse a deduplicated `BL`-callable (`RET`-terminated) stub
    /// within ±`max_branch_dist` of `site_pc` for `ADRP X<rd>, target_page`
    /// where `x30` is proven dead.
    pub fn alloc_adrp_bl_stub(
        &mut self,
        site_pc: u64,
        rd: u8,
        target_page: u64,
    ) -> Result<(u32, u64), String> {
        if let Some(existing) = self.bl_dedup.get(&(rd, target_page)) {
            for &stub_pc in existing {
                if stub_pc.abs_diff(site_pc) <= self.max_branch_dist {
                    if let Some(site_bl) = encode_bl(site_pc, stub_pc) {
                        self.bl_dedup_hits += 1;
                        return Ok((site_bl, stub_pc));
                    }
                }
            }
        }
        const BL_STUB_SZ: usize = 8;
        let mut chunk_idx = self.chunks.iter().position(|c| {
            if c.next_offset + BL_STUB_SZ > c.bytes.len() {
                return false;
            }
            let stub_pc = c.vmaddr + c.next_offset as u64;
            stub_pc.abs_diff(site_pc) <= self.max_branch_dist
                && encode_bl(site_pc, stub_pc).is_some()
        });
        if chunk_idx.is_none() {
            chunk_idx = self.alloc_chunk_near(
                site_pc,
                &[
                    0x100_0000, // 16 MiB
                    0x80_0000,  // 8 MiB
                    0x40_0000,  // 4 MiB
                    0x20_0000,  // 2 MiB
                    0x10_0000,  // 1 MiB
                    0x4_0000,   // 256 KiB
                    0x1_0000,   // 64 KiB
                    CACHE_PAGE_SIZE,
                ],
            );
        }
        let idx = chunk_idx.ok_or_else(|| {
            let total_gap_mb = self
                .free_gaps
                .iter()
                .map(|&(s, e)| e.saturating_sub(s))
                .sum::<u64>()
                >> 20;
            let used_stub_mb = self.total_stub_bytes() >> 20;
            let total_stubs: usize = self.chunks.iter().map(|c| c.stub_count).sum();
            format!(
                "shared_text_aot: no stub gap within +-{}MiB of {site_pc:#x} (chunks={}/{}, stubs={total_stubs}/{used_stub_mb}MB, blHits={}, gaps={}, gapMB={total_gap_mb})",
                self.max_branch_dist / (1024 * 1024),
                self.chunks.len(),
                self.max_chunks,
                self.bl_dedup_hits,
                self.free_gaps.len(),
            )
        })?;
        let chunk = &mut self.chunks[idx];
        let stub_pc = chunk.vmaddr + chunk.next_offset as u64;
        let site_bl = encode_bl(site_pc, stub_pc).ok_or_else(|| {
            format!("shared_text_aot: BL stub at {stub_pc:#x} out of range from {site_pc:#x}")
        })?;
        let stub_adrp = encode_adrp(rd, stub_pc, target_page).ok_or_else(|| {
            format!(
                "shared_text_aot: target page {target_page:#x} out of +-4GiB range from BL stub {stub_pc:#x}"
            )
        })?;
        let helper_va = chunk.bl_helper_vas[rd as usize];
        let tail_b = encode_b(stub_pc + 4, helper_va).ok_or_else(|| {
            format!(
                "shared_text_aot: BL helper {helper_va:#x} out of range from {:#x}",
                stub_pc + 4
            )
        })?;
        let slot = chunk.next_offset;
        chunk.bytes[slot..slot + 4].copy_from_slice(&stub_adrp.to_le_bytes());
        chunk.bytes[slot + 4..slot + 8].copy_from_slice(&tail_b.to_le_bytes());
        chunk.next_offset += BL_STUB_SZ;
        chunk.stub_count += 1;
        self.bl_dedup.entry((rd, target_page)).or_default().push(stub_pc);
        Ok((site_bl, stub_pc))
    }

    /// Allocate an 8-byte `BL`-callable stub (`<orig add(s)>; B relptr_helper[rd]`)
    /// for a Swift/ObjC `RelativeDirectPointer` addition where `x30` is proven dead.
    pub fn alloc_relptr_norm_stub(
        &mut self,
        site_pc: u64,
        orig_add_insn: u32,
        rd: u8,
    ) -> Result<(u32, u64), String> {
        if rd >= 30 || rd == 18 {
            return Err(format!("shared_text_aot: unsupported relptr rd=x{rd}"));
        }
        const STUB_SZ: usize = 8;
        const HELPER_RESERVE: usize = 52 * 4;
        let mut chunk_idx = self.chunks.iter().position(|c| {
            let need = STUB_SZ + if c.relptr_helper_vas[rd as usize] == 0 { HELPER_RESERVE } else { 0 };
            if c.next_offset + need > c.bytes.len() {
                return false;
            }
            let stub_pc = c.vmaddr + (c.next_offset + need - STUB_SZ) as u64;
            stub_pc.abs_diff(site_pc) <= self.max_branch_dist
                && encode_bl(site_pc, stub_pc).is_some()
        });
        if chunk_idx.is_none() {
            chunk_idx = self.alloc_chunk_near(
                site_pc,
                &[0x10_0000, 0x4_0000, 0x1_0000, CACHE_PAGE_SIZE],
            );
        }
        let idx = chunk_idx.ok_or_else(|| {
            format!("shared_text_aot: no relptr stub chunk within +-128MiB of {site_pc:#x}")
        })?;
        let chunk = &mut self.chunks[idx];
        let helper_va = chunk.ensure_relptr_helper(rd).ok_or_else(|| {
            format!("shared_text_aot: failed to emit relptr helper for x{rd}")
        })?;
        let stub_pc = chunk.vmaddr + chunk.next_offset as u64;
        let site_bl = encode_bl(site_pc, stub_pc).ok_or_else(|| {
            format!("shared_text_aot: relptr BL stub at {stub_pc:#x} out of range from {site_pc:#x}")
        })?;
        let tail_b = encode_b(stub_pc + 4, helper_va).ok_or_else(|| {
            format!("shared_text_aot: relptr helper {helper_va:#x} out of range from {:#x}", stub_pc + 4)
        })?;
        let slot = chunk.next_offset;
        chunk.bytes[slot..slot + 4].copy_from_slice(&orig_add_insn.to_le_bytes());
        chunk.bytes[slot + 4..slot + 8].copy_from_slice(&tail_b.to_le_bytes());
        chunk.next_offset += STUB_SZ;
        chunk.stub_count += 1;
        Ok((site_bl, stub_pc))
    }

    /// Allocate a 20-byte `B`-branch stub for a `RelativeDirectPointer` site
    /// where `x30` may be live:
    ///   `<orig add(s)>; str x30, [sp, #-16]!; bl relptr_helper[rd]; ldr x30, [sp], #16; b site_pc+4`
    pub fn alloc_relptr_norm_b_stub(
        &mut self,
        site_pc: u64,
        orig_add_insn: u32,
        rd: u8,
    ) -> Result<(u32, u64), String> {
        if rd >= 30 || rd == 18 {
            return Err(format!("shared_text_aot: unsupported relptr rd=x{rd}"));
        }
        const STUB_SZ: usize = 20;
        const HELPER_RESERVE: usize = 52 * 4;
        let mut chunk_idx = self.chunks.iter().position(|c| {
            let need = STUB_SZ + if c.relptr_helper_vas[rd as usize] == 0 { HELPER_RESERVE } else { 0 };
            if c.next_offset + need > c.bytes.len() {
                return false;
            }
            let stub_pc = c.vmaddr + (c.next_offset + need - STUB_SZ) as u64;
            let ret_pc = stub_pc + (STUB_SZ as u64 - 4);
            stub_pc.abs_diff(site_pc) <= self.max_branch_dist
                && ret_pc.abs_diff(site_pc + 4) <= self.max_branch_dist
                && encode_b(site_pc, stub_pc).is_some()
                && encode_b(ret_pc, site_pc + 4).is_some()
        });
        if chunk_idx.is_none() {
            chunk_idx = self.alloc_chunk_near(
                site_pc,
                &[0x10_0000, 0x4_0000, 0x1_0000, CACHE_PAGE_SIZE],
            );
        }
        let idx = chunk_idx.ok_or_else(|| {
            format!("shared_text_aot: no relptr B stub chunk within +-128MiB of {site_pc:#x}")
        })?;
        let chunk = &mut self.chunks[idx];
        let helper_va = chunk.ensure_relptr_helper(rd).ok_or_else(|| {
            format!("shared_text_aot: failed to emit relptr helper for x{rd}")
        })?;
        let stub_pc = chunk.vmaddr + chunk.next_offset as u64;
        let site_b = encode_b(site_pc, stub_pc).ok_or_else(|| {
            format!("shared_text_aot: relptr B stub at {stub_pc:#x} out of range from {site_pc:#x}")
        })?;
        let call_helper = encode_bl(stub_pc + 8, helper_va).ok_or_else(|| {
            format!("shared_text_aot: relptr helper {helper_va:#x} out of range from {:#x}", stub_pc + 8)
        })?;
        let ret_b = encode_b(stub_pc + 16, site_pc + 4).ok_or_else(|| {
            format!("shared_text_aot: relptr return branch from {:#x} out of range", stub_pc + 16)
        })?;
        let slot = chunk.next_offset;
        chunk.bytes[slot..slot + 4].copy_from_slice(&orig_add_insn.to_le_bytes());
        chunk.bytes[slot + 4..slot + 8].copy_from_slice(&0xf81f_0ffeu32.to_le_bytes()); // STR X30, [SP, #-16]!
        chunk.bytes[slot + 8..slot + 12].copy_from_slice(&call_helper.to_le_bytes());
        chunk.bytes[slot + 12..slot + 16].copy_from_slice(&0xf841_07feu32.to_le_bytes()); // LDR X30, [SP], #16
        chunk.bytes[slot + 16..slot + 20].copy_from_slice(&ret_b.to_le_bytes());
        chunk.next_offset += STUB_SZ;
        chunk.stub_count += 1;
        Ok((site_b, stub_pc))
    }

    /// Allocate a function-entry wrapper stub within ±`max_branch_dist` of `site_pc`
    /// that normalizes `X<arg_reg>` (`arg_reg <= 3`) from a per-process compact
    /// `privateDataBase` pointer back to its nominal `sharedTextBase + cacheOffset`
    /// via `[x18, #0xfd0]` (`hm_shared_text_compact_to_nominal_ptr`), then executes
    /// `orig_first_insn` and branches back to `site_pc + 4`.
    ///
    /// Used to wrap `/usr/lib/system/libdyld.dylib`'s `_dyld_find_protocol_conformance`
    /// so dyld's preoptimized Swift metadata hash table matches ObjC/Swift classes
    /// living in compacted `privateDataBase`.
    pub fn alloc_compact_arg_normalize_stub(
        &mut self,
        site_pc: u64,
        orig_first_insn: u32,
        arg_reg: u8,
    ) -> Result<(u32, u64), String> {
        if arg_reg > 3 {
            return Err(format!("shared_text_aot: unsupported arg_reg=x{arg_reg}"));
        }
        // Support unconditional `B <target>` (e.g. an entry `ADRP` already
        // rewritten by `rewrite_text_chunked` into `B <adrp_stub>`): tail-chain
        // directly to `<target>` instead of executing `orig_first_insn` inline.
        let chained_b_target = if (orig_first_insn & 0xfc00_0000) == 0x1400_0000 {
            let imm26 = ((orig_first_insn & 0x03ff_ffff) as i32) << 6 >> 6;
            site_pc.checked_add_signed((imm26 as i64) * 4)
        } else {
            None
        };
        // Reject other PC-relative first instructions (BL, B.cond/CBZ/TBZ, ADR/ADRP, LDR lit)
        let is_pc_rel = (chained_b_target.is_none() && (orig_first_insn & 0x7c00_0000) == 0x1400_0000)
            || (orig_first_insn & 0x7e00_0000) == 0x3400_0000
            || (orig_first_insn & 0x7e00_0000) == 0x3600_0000
            || (orig_first_insn & 0xff00_0010) == 0x5400_0000
            || (orig_first_insn & 0x1f00_0000) == 0x1000_0000
            || (orig_first_insn & 0x3b00_0000) == 0x1800_0000;
        if is_pc_rel {
            return Err(format!(
                "shared_text_aot: refusing to relocate PC-relative entry insn {orig_first_insn:#010x}"
            ));
        }
        let stub_sz: usize = if chained_b_target.is_some() { 14 * 4 } else { 15 * 4 };
        let mut chunk_idx = self.chunks.iter().position(|c| {
            if c.next_offset + stub_sz > c.bytes.len() {
                return false;
            }
            let stub_pc = c.vmaddr + c.next_offset as u64;
            let ret_pc = stub_pc + (stub_sz as u64 - 4);
            let exit_target = chained_b_target.unwrap_or(site_pc + 4);
            stub_pc.abs_diff(site_pc) <= self.max_branch_dist
                && ret_pc.abs_diff(exit_target) <= self.max_branch_dist
                && encode_b(site_pc, stub_pc).is_some()
                && encode_b(ret_pc, exit_target).is_some()
        });
        if chunk_idx.is_none() {
            chunk_idx = self.alloc_chunk_near(
                site_pc,
                &[0x4_0000, 0x1_0000, CACHE_PAGE_SIZE],
            );
        }
        let idx = chunk_idx.ok_or_else(|| {
            format!("shared_text_aot: no compact-arg stub chunk within +-128MiB of {site_pc:#x}")
        })?;
        let chunk = &mut self.chunks[idx];
        let stub_pc = chunk.vmaddr + chunk.next_offset as u64;
        let site_b = encode_b(site_pc, stub_pc).ok_or_else(|| {
            format!("shared_text_aot: compact-arg stub at {stub_pc:#x} out of range from {site_pc:#x}")
        })?;
        let a = arg_reg as u32;
        let mut words: Vec<u32> = vec![
            0xb400_01a0 | a,             // cbz  x<a>, .Lskip (+13)
            0xa9bd_07e0,                 // stp  x0, x1, [sp, #-48]!
            0xa901_0fe2,                 // stp  x2, x3, [sp, #16]
            0xa902_7bfd,                 // stp  x29, x30, [sp, #32]
            0xaa00_03e0 | (a << 16),     // mov  x0, x<a>
            0xf947_f641,                 // ldr  x1, [x18, #0xfe8]
            0xf947_ea50,                 // ldr  x16, [x18, #0xfd0]
            0xb400_0070,                 // cbz  x16, .Lrestore (+3)
            0xd63f_0200,                 // blr  x16
            0xf900_03e0 | (a << 10),     // str  x0, [sp, #(a*8)]
            0xa942_7bfd,                 // ldp  x29, x30, [sp, #32]
            0xa941_0fe2,                 // ldp  x2, x3, [sp, #16]
            0xa8c3_07e0,                 // ldp  x0, x1, [sp], #48
        ];
        if let Some(target) = chained_b_target {
            let chain_b = encode_b(stub_pc + 13 * 4, target).ok_or_else(|| {
                format!("shared_text_aot: compact-arg chained B to {target:#x} out of range")
            })?;
            words.push(chain_b);
        } else {
            let ret_b = encode_b(stub_pc + 14 * 4, site_pc + 4).ok_or_else(|| {
                format!("shared_text_aot: compact-arg return branch from {:#x} out of range", stub_pc + 14 * 4)
            })?;
            words.push(orig_first_insn);
            words.push(ret_b);
        }
        let slot = chunk.next_offset;
        for (i, w) in words.iter().enumerate() {
            chunk.bytes[slot + i * 4..slot + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        chunk.next_offset += stub_sz;
        chunk.stub_count += 1;
        Ok((site_b, stub_pc))
    }

    /// Allocate a stub for a function entry point at `site_pc` (`orig_first_insn`)
    /// that normalizes `X<arg_reg>` (`arg_reg <= 3`) from a nominal `sharedTextBase`
    /// PrivateData pointer (`[x18, #0xfd8]..+[x18, #0xfe0]`) to its per-process
    /// compact `privateDataBase` pointer via `[x18, #0xff8]`
    /// (`hm_shared_text_nominal_to_compact_ptr`), then executes `orig_first_insn`
    /// and branches back to `site_pc + 4`.
    ///
    /// Fast path for already-compact or heap pointers is 5 inline instructions
    /// (~1 ns) with zero calls; nominal pointers resolve in ~5 ns instead of a
    /// ~15 us SIGSEGV kernel roundtrip (3,000x faster). Used to wrap hot
    /// `libswiftCore` (`swift_getTypeContextDescriptor`, `swift_conformsToProtocol2`)
    /// and `libobjc` (`objc_retain`, `objc_release`, `objc_autorelease`) entries.
    pub fn alloc_nominal_arg_to_compact_stub(
        &mut self,
        site_pc: u64,
        orig_first_insn: u32,
        arg_reg: u8,
    ) -> Result<(u32, u64), String> {
        if arg_reg > 15 {
            return Err(format!("shared_text_aot: unsupported arg_reg=x{arg_reg}"));
        }
        let chained_b_target = if (orig_first_insn & 0xfc00_0000) == 0x1400_0000 {
            let imm26 = ((orig_first_insn & 0x03ff_ffff) as i32) << 6 >> 6;
            site_pc.checked_add_signed((imm26 as i64) * 4)
        } else {
            None
        };
        let is_pc_rel = (chained_b_target.is_none() && (orig_first_insn & 0x7c00_0000) == 0x1400_0000)
            || (orig_first_insn & 0x7e00_0000) == 0x3400_0000
            || (orig_first_insn & 0x7e00_0000) == 0x3600_0000
            || (orig_first_insn & 0xff00_0010) == 0x5400_0000
            || (orig_first_insn & 0x1f00_0000) == 0x1000_0000
            || (orig_first_insn & 0x3b00_0000) == 0x1800_0000;
        if is_pc_rel {
            return Err(format!(
                "shared_text_aot: refusing to relocate PC-relative entry insn {orig_first_insn:#010x}"
            ));
        }
        // 30 words if chained B, 31 words otherwise.
        // Preserves ALL caller-saved GPRs x0..x15 + x29/x30 on the slow path so
        // mid-function sites (including Swift `x8` sret and `libobjc` `x8`) are
        // completely safe across `hm_shared_text_nominal_to_compact_ptr`:
        //  0: ldr  x16, [x18, #0xfd8]       (nominal_lo)
        //  1: sub  x16, x<a>, x16
        //  2: ldr  x17, [x18, #0xfe0]       (nominal_span)
        //  3: cmp  x16, x17
        //  4: b.hs .Lskip (+25 -> word 29)  (fast path: already compact/heap/null)
        //  5: stp  x0, x1, [sp, #-144]!
        //  6..13: stp x2..x15, x29/x30
        // 14: mov  x0, x<a>
        // 15: ldr  x1, [x18, #0xfe8]        (guest handle)
        // 16: ldr  x16, [x18, #0xff8]       (hm_shared_text_nominal_to_compact_ptr)
        // 17: cbz  x16, .Lrestore (+3 -> word 20)
        // 18: blr  x16
        // 19: str  x0, [sp, #(a*8)]
        // 20..28: ldp x29/x30, x14..x0, [sp], #144
        // 29: orig_first_insn (or chained B)
        // 30: b site_pc+4 (omitted if chained B)
        let stub_sz: usize = if chained_b_target.is_some() { 30 * 4 } else { 31 * 4 };
        let mut chunk_idx = self.chunks.iter().position(|c| {
            if c.next_offset + stub_sz > c.bytes.len() {
                return false;
            }
            let stub_pc = c.vmaddr + c.next_offset as u64;
            let ret_pc = stub_pc + (stub_sz as u64 - 4);
            let exit_target = chained_b_target.unwrap_or(site_pc + 4);
            stub_pc.abs_diff(site_pc) <= self.max_branch_dist
                && ret_pc.abs_diff(exit_target) <= self.max_branch_dist
                && encode_b(site_pc, stub_pc).is_some()
                && encode_b(ret_pc, exit_target).is_some()
        });
        if chunk_idx.is_none() {
            chunk_idx = self.alloc_chunk_near(
                site_pc,
                &[0x4_0000, 0x1_0000, CACHE_PAGE_SIZE],
            );
        }
        let idx = chunk_idx.ok_or_else(|| {
            format!("shared_text_aot: no nominal-arg stub chunk within +-128MiB of {site_pc:#x}")
        })?;
        let chunk = &mut self.chunks[idx];
        let stub_pc = chunk.vmaddr + chunk.next_offset as u64;
        let site_b = encode_b(site_pc, stub_pc).ok_or_else(|| {
            format!("shared_text_aot: nominal-arg stub at {stub_pc:#x} out of range from {site_pc:#x}")
        })?;
        let a = arg_reg as u32;
        let mut words: Vec<u32> = vec![
            0xf947_ee50,                 // ldr  x16, [x18, #0xfd8]
            0xcb10_0010 | (a << 5),      // sub  x16, x<a>, x16
            0xf947_f251,                 // ldr  x17, [x18, #0xfe0]
            0xeb11_021f,                 // cmp  x16, x17
            0x5400_0322,                 // b.hs .Lskip (+25)
            0xa9b7_07e0,                 // stp  x0, x1, [sp, #-144]!
            0xa901_0fe2,                 // stp  x2, x3, [sp, #16]
            0xa902_17e4,                 // stp  x4, x5, [sp, #32]
            0xa903_1fe6,                 // stp  x6, x7, [sp, #48]
            0xa904_27e8,                 // stp  x8, x9, [sp, #64]
            0xa905_2fea,                 // stp  x10, x11, [sp, #80]
            0xa906_37ec,                 // stp  x12, x13, [sp, #96]
            0xa907_3fee,                 // stp  x14, x15, [sp, #112]
            0xa908_7bfd,                 // stp  x29, x30, [sp, #128]
            0xaa00_03e0 | (a << 16),     // mov  x0, x<a>
            0xf947_f641,                 // ldr  x1, [x18, #0xfe8]
            0xf947_fe50,                 // ldr  x16, [x18, #0xff8]
            0xb400_0070,                 // cbz  x16, .Lrestore (+3)
            0xd63f_0200,                 // blr  x16
            0xf900_03e0 | (a << 10),     // str  x0, [sp, #(a*8)]
            0xa948_7bfd,                 // ldp  x29, x30, [sp, #128]
            0xa947_3fee,                 // ldp  x14, x15, [sp, #112]
            0xa946_37ec,                 // ldp  x12, x13, [sp, #96]
            0xa945_2fea,                 // ldp  x10, x11, [sp, #80]
            0xa944_27e8,                 // ldp  x8, x9, [sp, #64]
            0xa943_1fe6,                 // ldp  x6, x7, [sp, #48]
            0xa942_17e4,                 // ldp  x4, x5, [sp, #32]
            0xa941_0fe2,                 // ldp  x2, x3, [sp, #16]
            0xa8c9_07e0,                 // ldp  x0, x1, [sp], #144
        ];
        if let Some(target) = chained_b_target {
            let chain_b = encode_b(stub_pc + 29 * 4, target).ok_or_else(|| {
                format!("shared_text_aot: nominal-arg chained B to {target:#x} out of range")
            })?;
            words.push(chain_b);
        } else {
            let ret_b = encode_b(stub_pc + 30 * 4, site_pc + 4).ok_or_else(|| {
                format!("shared_text_aot: nominal-arg return branch from {:#x} out of range", stub_pc + 30 * 4)
            })?;
            words.push(orig_first_insn);
            words.push(ret_b);
        }
        let slot = chunk.next_offset;
        for (i, w) in words.iter().enumerate() {
            chunk.bytes[slot + i * 4..slot + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        chunk.next_offset += stub_sz;
        chunk.stub_count += 1;
        Ok((site_b, stub_pc))
    }
}

/// Rewrite Swift/ObjC `RelativeDirectPointer` `LDRSW/LDURSW + ADD(S)` pairs in a
/// `__TEXT` slice so pointers landing in `PrivateData` are normalized from
/// nominal `0x61...` addresses to per-process compact `0x62...` slot addresses.
///
/// Returns `(rewritten_count, skipped_x30_live_count)`.
pub fn rewrite_relptrs_chunked(
    text_bytes: &mut [u8],
    text_vmaddr: u64,
    pool: &mut SharedTextStubPool,
) -> Result<(usize, usize), String> {
    if text_vmaddr & 3 != 0 {
        return Err("shared_text_aot: text_vmaddr must be 4-byte aligned".into());
    }
    let insn_count = text_bytes.len() / 4;
    let mut add_targets: Vec<(usize, u32, u8)> = Vec::new();
    let mut seen_add: BTreeSet<usize> = BTreeSet::new();

    for i in 0..insn_count {
        let off = i * 4;
        let word = u32::from_le_bytes([
            text_bytes[off],
            text_bytes[off + 1],
            text_bytes[off + 2],
            text_bytes[off + 3],
        ]);
        // LDRSW Xt, [Xn, #imm] (unsigned offset) or LDURSW Xt, [Xn, #simm9]
        let is_ldrsw = (word & 0xffc0_0000) == 0xb980_0000
            || (word & 0xffe0_0c00) == 0xb880_0000;
        if !is_ldrsw {
            continue;
        }
        let rt = (word & 0x1f) as u8;
        if rt == 31 {
            continue;
        }
        // Track derived offset register from `AND Xd, X<rt>, #imm` (e.g. Swift
        // `RelativeIndirectablePointer::get()` clearing indirect bit 0:
        //   ldrsw x8, [x0]; cbz w8, ...; and x9, x8, #~1; add x17, x9, x0)
        let mut derived_rt: Option<u8> = None;
        for j in (i + 1)..(i + 7).min(insn_count) {
            let joff = j * 4;
            let nxt = u32::from_le_bytes([
                text_bytes[joff],
                text_bytes[joff + 1],
                text_bytes[joff + 2],
                text_bytes[joff + 3],
            ]);
            // AND Xd, Xn, #imm (64-bit logical immediate: op=0x9200_0000..0x927f_ffff)
            if (nxt & 0xff80_0000) == 0x9200_0000 {
                let and_rd = (nxt & 0x1f) as u8;
                let and_rn = ((nxt >> 5) & 0x1f) as u8;
                if and_rn == rt && and_rd < 31 {
                    derived_rt = Some(and_rd);
                }
            }
            // ADD/ADDS Xd, Xn, Xm (64-bit shifted reg, shift=0, imm6=0)
            if (nxt & 0xdfe0_fc00) == 0x8b00_0000 {
                let rd = (nxt & 0x1f) as u8;
                let rn = ((nxt >> 5) & 0x1f) as u8;
                let rm = ((nxt >> 16) & 0x1f) as u8;
                let uses_offset = rn == rt
                    || rm == rt
                    || derived_rt.is_some_and(|d| rn == d || rm == d);
                if uses_offset && rd < 30 && rd != 18 && seen_add.insert(j) {
                    add_targets.push((j, nxt, rd));
                    break;
                }
            }
        }
    }

    let mut rewritten = 0usize;
    let mut b_fallback = 0usize;
    for (idx, orig_insn, rd) in add_targets {
        let off = idx * 4;
        let pc = text_vmaddr + off as u64;
        let alloc_res = if is_x30_dead_after_adrp(text_bytes, idx) {
            pool.alloc_relptr_norm_stub(pc, orig_insn, rd)
        } else {
            b_fallback += 1;
            pool.alloc_relptr_norm_b_stub(pc, orig_insn, rd)
        };
        if let Ok((site_branch, _stub_pc)) = alloc_res {
            text_bytes[off..off + 4].copy_from_slice(&site_branch.to_le_bytes());
            rewritten += 1;
        }
    }
    Ok((rewritten, b_fallback))
}

/// Rewrite a `__TEXT` slice in place using a chunked `SharedTextStubPool` and
/// multi-segment `SharedTextDomainLayout` (including compacted private data
/// remapping).
pub fn rewrite_text_chunked(
    text_bytes: &mut [u8],
    text_vmaddr: u64,
    layout: &SharedTextDomainLayout,
    pool: &mut SharedTextStubPool,
) -> Result<SharedTextChunkedRewriteStats, String> {
    if text_vmaddr & 3 != 0 {
        return Err("shared_text_aot: text_vmaddr must be 4-byte aligned".into());
    }
    let insn_count = text_bytes.len() / 4;
    let mut stats = SharedTextChunkedRewriteStats {
        total_instructions: insn_count,
        ..Default::default()
    };

    for idx in 0..insn_count {
        let off = idx * 4;
        let pc = text_vmaddr + off as u64;
        let word = u32::from_le_bytes([
            text_bytes[off],
            text_bytes[off + 1],
            text_bytes[off + 2],
            text_bytes[off + 3],
        ]);

        if let Some((rd, target_page)) = decode_adrp(pc, word) {
            match layout.classify_target(target_page) {
                RelocationDomain::PrivateData => {
                    if rd == 31 {
                        stats.kept_text_adrp_count += 1;
                        continue;
                    }
                    let effective_target = layout
                        .remap_private_target(target_page)
                        .unwrap_or(target_page);
                    let alloc_res =
                        if rd != 30 && is_x30_dead_after_adrp(text_bytes, idx) {
                            pool.alloc_adrp_bl_stub(pc, rd, effective_target)
                        } else {
                            pool.alloc_adrp_stub(pc, rd, effective_target)
                        };
                    match alloc_res {
                        Ok((site_branch, _stub_pc)) => {
                            text_bytes[off..off + 4].copy_from_slice(&site_branch.to_le_bytes());
                            stats.rewritten_adrp_count += 1;
                        }
                        Err(_) => {
                            // Some iOS subcaches have >254 MiB of contiguous
                            // mapped VA with no unmapped gap within +-127 MiB.
                            // Leave the original ADRP intact so runtime
                            // SharedTextNominalRedirect handles any access.
                            stats.kept_text_adrp_count += 1;
                        }
                    }
                }
                RelocationDomain::SharedText | RelocationDomain::External => {
                    stats.kept_text_adrp_count += 1;
                }
            }
        } else if let Some((_, tgt)) = decode_adr(pc, word) {
            if layout.classify_target(tgt) == RelocationDomain::PrivateData {
                stats.cross_segment_adr_count += 1;
            }
        } else if let Some(tgt) = decode_ldr_literal(pc, word) {
            if layout.classify_target(tgt) == RelocationDomain::PrivateData {
                stats.cross_segment_ldr_literal_count += 1;
            }
        }
    }

    Ok(stats)
}

/// Audit an ObjC `__objc_methlist` section for 32-bit relative method list
/// safety under global Shared-TEXT.
///
/// Relative method lists (`entsize_and_flags & 0x8000_0000 != 0`) store three
/// signed 32-bit offsets (`name_rel`, `types_rel`, `imp_rel`) per method. When
/// all targets remain inside `SharedText` (`__TEXT` / `__OBJC_RO` / shareable
/// `__DATA_CONST`), the method list works unmodified in the global shared map.
pub fn audit_objc_methlist_section(
    bytes: &[u8],
    section_va: u64,
    layout: &SharedTextDomainLayout,
) -> ObjcMethlistAudit {
    let mut audit = ObjcMethlistAudit::default();
    let mut off = 0usize;
    while off + 8 <= bytes.len() {
        let entsize_and_flags = u32::from_le_bytes([
            bytes[off],
            bytes[off + 1],
            bytes[off + 2],
            bytes[off + 3],
        ]);
        let count = u32::from_le_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]) as usize;
        let is_small = (entsize_and_flags & 0x8000_0000) != 0;
        let is_direct_sel = (entsize_and_flags & 0x4000_0000) != 0;
        let entsize = (entsize_and_flags & 0x0000_ffff) as usize;
        if entsize == 0 {
            break;
        }
        let Some(body_bytes) = count.checked_mul(entsize) else {
            break;
        };
        let Some(list_end) = off.checked_add(8).and_then(|v| v.checked_add(body_bytes)) else {
            break;
        };
        if list_end > bytes.len() {
            break;
        }
        audit.method_lists += 1;
        audit.total_methods += count;

        if is_small && entsize >= 12 {
            audit.relative_method_lists += 1;
            if is_direct_sel {
                audit.direct_selector_lists += 1;
            }
            for i in 0..count {
                let entry_off = off + 8 + i * entsize;
                let entry_va = section_va + entry_off as u64;
                for field_idx in 0..3usize {
                    let foff = entry_off + field_idx * 4;
                    let rel = i32::from_le_bytes([
                        bytes[foff],
                        bytes[foff + 1],
                        bytes[foff + 2],
                        bytes[foff + 3],
                    ]);
                    if rel == 0 {
                        continue;
                    }
                    let field_va = entry_va + (field_idx as u64) * 4;
                    let target_va = field_va.wrapping_add_signed(rel as i64);
                    match layout.classify_target(target_va) {
                        RelocationDomain::SharedText => audit.intra_shared_text_refs += 1,
                        RelocationDomain::PrivateData => {
                            audit.cross_domain_private_refs += 1;
                            if audit.sample_private_refs.len() < 16 {
                                audit.sample_private_refs.push(target_va);
                            }
                        }
                        RelocationDomain::External => audit.external_refs += 1,
                    }
                }
            }
        } else {
            audit.pointer_method_lists += 1;
        }

        off = (list_end + 3) & !3;
    }
    audit
}

/// Decode a Swift 32-bit `RelativeIndirectablePointer<T>` at `field_va`.
///
/// Bit 0 of `raw_rel` indicates indirection through a GOT entry (`true`); the
/// remaining signed offset `(raw_rel & !1)` is added to `field_va`.
#[inline]
pub fn decode_swift_relative_indirectable(field_va: u64, raw_rel: i32) -> (u64, bool) {
    let is_indirect = (raw_rel & 1) != 0;
    let signed_off = (raw_rel & !1) as i64;
    (field_va.wrapping_add_signed(signed_off), is_indirect)
}

/// Audit a Swift `__swift5_*` metadata section (`__swift5_types`,
/// `__swift5_proto`, `__swift5_protos`, `__swift5_fieldmd`, `__swift5_capture`,
/// `__swift5_assocty`, `__swift5_builtin`, `__swift5_typeref`) for 32-bit
/// relative pointer & `RelativeIndirectablePointer` GOT safety under global
/// Shared-TEXT.
///
/// `read_va(va, len)` allows inspecting descriptors and GOT slots referenced by
/// the section; pass `|_, _| None` if only section-level offsets are available.
pub fn audit_swift5_section<F>(
    section_name: &str,
    bytes: &[u8],
    section_va: u64,
    layout: &SharedTextDomainLayout,
    read_va: F,
) -> SwiftRelativeAudit
where
    F: Fn(u64, usize) -> Option<Vec<u8>>,
{
    let mut audit = SwiftRelativeAudit::default();
    if !section_name.starts_with("__swift5_") {
        return audit;
    }
    audit.sections_audited = 1;

    let classify_ref = |audit: &mut SwiftRelativeAudit,
                        target_va: u64,
                        is_indirect: bool,
                        read_va: &F| {
        audit.total_relative_pointers += 1;
        let in_data_const = range_contains(&layout.all_data_const_va_ranges, target_va);
        let in_mutable_data = range_contains(&layout.mutable_data_va_ranges, target_va);
        if in_data_const {
            if is_indirect || layout.classify_target(target_va) == RelocationDomain::PrivateData {
                audit.got_data_const_refs += 1;
                audit.requires_ro_const_mirror = true;
                if audit.sample_got_refs.len() < 16 {
                    audit.sample_got_refs.push(target_va);
                }
                if is_indirect {
                    if let Some(slot_bytes) = read_va(target_va, 8) {
                        if slot_bytes.len() == 8 {
                            let ptr = u64::from_le_bytes(slot_bytes[..8].try_into().unwrap());
                            match layout.classify_target(ptr) {
                                RelocationDomain::SharedText => {
                                    audit.got_data_const_to_shared_text += 1;
                                }
                                RelocationDomain::PrivateData => {
                                    audit.got_data_const_to_private_data += 1;
                                }
                                RelocationDomain::External => {}
                            }
                        }
                    }
                }
            } else {
                // Direct reference into a pure-shareable __DATA_CONST page.
                audit.intra_shared_text_refs += 1;
            }
            return;
        }
        if in_mutable_data {
            audit.cross_domain_private_refs += 1;
            audit.requires_ro_const_mirror = true;
            if audit.sample_private_refs.len() < 16 {
                audit.sample_private_refs.push(target_va);
            }
            return;
        }
        match layout.classify_target(target_va) {
            RelocationDomain::SharedText => audit.intra_shared_text_refs += 1,
            RelocationDomain::PrivateData => {
                audit.cross_domain_private_refs += 1;
                audit.requires_ro_const_mirror = true;
                if audit.sample_private_refs.len() < 16 {
                    audit.sample_private_refs.push(target_va);
                }
            }
            RelocationDomain::External => audit.external_refs += 1,
        }
    };

    match section_name {
        "__swift5_types" | "__swift5_proto" | "__swift5_protos" => {
            for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
                let rel = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if rel == 0 {
                    continue;
                }
                let entry_va = section_va + (idx as u64) * 4;
                let desc_va = entry_va.wrapping_add_signed(rel as i64);
                classify_ref(&mut audit, desc_va, false, &read_va);

                if section_name == "__swift5_types" {
                    // TargetContextDescriptor: flags(u32) at +0, parent(RelativeIndirectablePointer) at +4
                    if let Some(hdr) = read_va(desc_va, 8) {
                        if hdr.len() >= 8 {
                            let parent_rel =
                                i32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                            if parent_rel != 0 {
                                let (parent_va, is_ind) =
                                    decode_swift_relative_indirectable(desc_va + 4, parent_rel);
                                classify_ref(&mut audit, parent_va, is_ind, &read_va);
                            }
                        }
                    }
                } else if section_name == "__swift5_proto" {
                    // TargetProtocolConformanceDescriptor:
                    //  +0: proto_ref (RelativeIndirectablePointer)
                    //  +4: type_ref  (RelativeIndirectablePointer / TypeReference)
                    //  +8: witness_pat (RelativeDirectPointer)
                    //  +12: flags (u32)
                    if let Some(hdr) = read_va(desc_va, 16) {
                        if hdr.len() >= 16 {
                            let proto_rel =
                                i32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                            let type_rel =
                                i32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                            let witness_rel =
                                i32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                            let flags =
                                u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
                            let type_ref_kind = (flags >> 3) & 0x7;

                            if proto_rel != 0 {
                                let (proto_va, is_ind) =
                                    decode_swift_relative_indirectable(desc_va, proto_rel);
                                classify_ref(&mut audit, proto_va, is_ind, &read_va);
                            }
                            if type_rel != 0 {
                                // TypeReferenceKind: 1 = IndirectTypeDescriptor, 3 = IndirectObjCClass
                                let is_ind = matches!(type_ref_kind, 1 | 3);
                                let type_va = (desc_va + 4).wrapping_add_signed(type_rel as i64);
                                classify_ref(&mut audit, type_va, is_ind, &read_va);
                            }
                            if witness_rel != 0 {
                                let witness_va =
                                    (desc_va + 8).wrapping_add_signed(witness_rel as i64);
                                classify_ref(&mut audit, witness_va, false, &read_va);
                            }
                        }
                    }
                }
            }
        }
        "__swift5_fieldmd" => {
            // FieldDescriptor: mangledTypeName(+0), superclass(+4), kind(u16)+size(u16)+numFields(u32)
            let mut off = 0usize;
            while off + 16 <= bytes.len() {
                let name_rel = i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
                let super_rel = i32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
                let field_record_size =
                    u16::from_le_bytes(bytes[off + 10..off + 12].try_into().unwrap()) as usize;
                let num_fields =
                    u32::from_le_bytes(bytes[off + 12..off + 16].try_into().unwrap()) as usize;
                let rec_va = section_va + off as u64;
                if name_rel != 0 {
                    classify_ref(
                        &mut audit,
                        rec_va.wrapping_add_signed(name_rel as i64),
                        false,
                        &read_va,
                    );
                }
                if super_rel != 0 {
                    classify_ref(
                        &mut audit,
                        (rec_va + 4).wrapping_add_signed(super_rel as i64),
                        false,
                        &read_va,
                    );
                }
                let Some(fields_bytes) = num_fields.checked_mul(field_record_size) else {
                    break;
                };
                let Some(next) = off.checked_add(16).and_then(|v| v.checked_add(fields_bytes))
                else {
                    break;
                };
                if next > bytes.len() || field_record_size == 0 && num_fields > 0 {
                    break;
                }
                off = next;
            }
        }
        _ => {}
    }

    audit
}

/// Audit an ARM64 `__TEXT` code buffer against `data_ranges` (half-open
/// `[start, end)` virtual address ranges of `__DATA`/`__DATA_CONST`).
pub fn audit_shared_text_code(
    text_bytes: &[u8],
    text_vmaddr: u64,
    data_ranges: &[(u64, u64)],
) -> SharedTextAudit {
    let mut report = SharedTextAudit {
        total_instructions: text_bytes.len() / 4,
        ..Default::default()
    };
    for (idx, chunk) in text_bytes.chunks_exact(4).enumerate() {
        let pc = text_vmaddr + (idx as u64) * 4;
        let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if let Some((_, tgt_page)) = decode_adrp(pc, word) {
            if range_contains(data_ranges, tgt_page) {
                report.adrp_data_hits += 1;
            } else {
                report.adrp_text_kept += 1;
            }
        } else if let Some((_, tgt)) = decode_adr(pc, word) {
            if range_contains(data_ranges, tgt) {
                report.adr_data_hits += 1;
            }
        } else if let Some(tgt) = decode_ldr_literal(pc, word) {
            if range_contains(data_ranges, tgt) {
                report.ldr_literal_data_hits += 1;
            }
        }
    }
    report.estimated_stub_bytes_ohos =
        report.adrp_data_hits * SharedTextTlsSource::X18Offset(0).stub_bytes();
    report.estimated_stub_bytes_macos =
        report.adrp_data_hits * SharedTextTlsSource::AppleTpidrroSlot(0).stub_bytes();
    report
}

/// Rewrite every `ADRP` in `text_bytes` whose target page falls in
/// `data_ranges` into an in-place `B stub` (default `SafeSpill` mode).
pub fn rewrite_text_for_shared_code(
    text_bytes: &mut [u8],
    text_vmaddr: u64,
    data_ranges: &[(u64, u64)],
    stub_base_vmaddr: u64,
    tls_source: SharedTextTlsSource,
) -> Result<SharedTextRewriteOutput, String> {
    rewrite_text_for_shared_code_with_mode(
        text_bytes,
        text_vmaddr,
        data_ranges,
        stub_base_vmaddr,
        tls_source,
        SharedTextStubMode::SafeSpill,
    )
}

/// Rewrite every `ADRP` in `text_bytes` whose target page falls in
/// `data_ranges` into an in-place `B stub` with selectable `SharedTextStubMode`.
pub fn rewrite_text_for_shared_code_with_mode(
    text_bytes: &mut [u8],
    text_vmaddr: u64,
    data_ranges: &[(u64, u64)],
    stub_base_vmaddr: u64,
    tls_source: SharedTextTlsSource,
    stub_mode: SharedTextStubMode,
) -> Result<SharedTextRewriteOutput, String> {
    if text_vmaddr & 3 != 0 || stub_base_vmaddr & 3 != 0 {
        return Err("shared_text_aot: text_vmaddr and stub_base_vmaddr must be 4-byte aligned".into());
    }
    let (tls_slot_imm, is_macos) = validate_tls_source(tls_source)?;

    let mut out = SharedTextRewriteOutput {
        stub_bytes: Vec::new(),
        rewritten_adrp_count: 0,
        kept_text_adrp_count: 0,
        cross_segment_adr_count: 0,
        cross_segment_ldr_literal_count: 0,
    };

    let insn_count = text_bytes.len() / 4;
    for idx in 0..insn_count {
        let off = idx * 4;
        let pc = text_vmaddr + off as u64;
        let word = u32::from_le_bytes([
            text_bytes[off],
            text_bytes[off + 1],
            text_bytes[off + 2],
            text_bytes[off + 3],
        ]);

        if let Some((rd, target_page)) = decode_adrp(pc, word) {
            if !range_contains(data_ranges, target_page) {
                out.kept_text_adrp_count += 1;
                continue;
            }
            if rd == 31 {
                // `ADRP xzr, ...` is a dead/nop write; keep untouched.
                out.kept_text_adrp_count += 1;
                continue;
            }

            let stub_pc = stub_base_vmaddr + out.stub_bytes.len() as u64;
            let site_b = emit_adrp_stub_words(
                &mut out.stub_bytes,
                pc,
                stub_pc,
                rd,
                target_page,
                tls_slot_imm,
                is_macos,
                stub_mode,
            )?;

            // Patch original ADRP in-place with `B stub_pc`
            text_bytes[off..off + 4].copy_from_slice(&site_b.to_le_bytes());
            out.rewritten_adrp_count += 1;
        } else if let Some((_, tgt)) = decode_adr(pc, word) {
            if range_contains(data_ranges, tgt) {
                out.cross_segment_adr_count += 1;
            }
        } else if let Some(tgt) = decode_ldr_literal(pc, word) {
            if range_contains(data_ranges, tgt) {
                out.cross_segment_ldr_literal_count += 1;
            }
        }
    }

    Ok(out)
}

/// Classify a Mach-O rebase target so shared `__TEXT` pointers and per-process
/// private `__DATA` pointers are relocated against their respective bases.
pub fn classify_relocation_target(
    raw_target: u64,
    text_ranges: &[(u64, u64)],
    data_ranges: &[(u64, u64)],
) -> RelocationDomain {
    if range_contains(text_ranges, raw_target) {
        RelocationDomain::SharedText
    } else if range_contains(data_ranges, raw_target) {
        RelocationDomain::PrivateData
    } else {
        RelocationDomain::External
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_b_target(pc: u64, insn: u32) -> Option<u64> {
        if (insn & 0xfc00_0000) != 0x1400_0000 {
            return None;
        }
        let imm26 = (((insn & 0x03ff_ffff) as i32) << 6) >> 6;
        pc.checked_add_signed((imm26 as i64) * 4)
    }

    #[test]
    fn adrp_encode_decode_roundtrip_and_rewrite_ohos_and_macos() {
        let text_vm = 0x1_0000_0000u64;
        let data_vm = 0x1_0004_0000u64;
        let data_ranges = [(data_vm, data_vm + 0x20000)];
        let stub_base = text_vm + 0x1_0000;

        let i0 = encode_adrp(8, text_vm, text_vm + 0x2000).unwrap();
        let i1 = encode_adrp(9, text_vm + 4, data_vm + 0x4000).unwrap();
        let i2 = encode_adrp(17, text_vm + 8, data_vm + 0x8000).unwrap();
        let i3 = 0xd503_201fu32;

        assert_eq!(decode_adrp(text_vm, i0), Some((8, text_vm + 0x2000)));
        assert_eq!(decode_adrp(text_vm + 4, i1), Some((9, data_vm + 0x4000)));
        assert_eq!(decode_adrp(text_vm + 8, i2), Some((17, data_vm + 0x8000)));

        let mut code_ohos = Vec::new();
        for w in [i0, i1, i2, i3] {
            code_ohos.extend_from_slice(&w.to_le_bytes());
        }
        let audit = audit_shared_text_code(&code_ohos, text_vm, &data_ranges);
        assert_eq!(audit.total_instructions, 4);
        assert_eq!(audit.adrp_text_kept, 1);
        assert_eq!(audit.adrp_data_hits, 2);
        assert_eq!(audit.estimated_stub_bytes_ohos, 48);
        assert_eq!(audit.estimated_stub_bytes_macos, 64);

        let mut code_macos = code_ohos.clone();

        let out_ohos = rewrite_text_for_shared_code(
            &mut code_ohos,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
        )
        .unwrap();
        assert_eq!(out_ohos.kept_text_adrp_count, 1);
        assert_eq!(out_ohos.rewritten_adrp_count, 2);
        assert_eq!(out_ohos.stub_bytes.len(), 48);

        // Verify x18 LDR immediate encodes offset 0x0ff0 (imm12 = 0x1fe)
        let stub1_ldr = u32::from_le_bytes(out_ohos.stub_bytes[8..12].try_into().unwrap());
        assert_eq!(
            stub1_ldr,
            0xf940_0000 | (((0x0ff0u32 / 8) << 10) | (18 << 5) | 17)
        );

        assert_eq!(u32::from_le_bytes(code_ohos[0..4].try_into().unwrap()), i0);
        assert_eq!(
            u32::from_le_bytes(code_ohos[4..8].try_into().unwrap()),
            encode_b(text_vm + 4, stub_base).unwrap()
        );
        assert_eq!(
            u32::from_le_bytes(code_ohos[8..12].try_into().unwrap()),
            encode_b(text_vm + 8, stub_base + 24).unwrap()
        );
        let stub2_w0 = u32::from_le_bytes(out_ohos.stub_bytes[24..28].try_into().unwrap());
        assert_eq!(stub2_w0, 0xf81f_0fe0 | 16);
        let stub2_w1 = u32::from_le_bytes(out_ohos.stub_bytes[28..32].try_into().unwrap());
        assert_eq!(
            decode_adrp(stub_base + 28, stub2_w1),
            Some((17, data_vm + 0x8000))
        );

        let mut code_fast = code_macos.clone();
        let out_macos = rewrite_text_for_shared_code(
            &mut code_macos,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::AppleTpidrroSlot(259),
        )
        .unwrap();
        assert_eq!(out_macos.rewritten_adrp_count, 2);
        assert_eq!(out_macos.stub_bytes.len(), 64);

        let mut code_ded = code_fast.clone();
        let out_fast = rewrite_text_for_shared_code_with_mode(
            &mut code_fast,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::FastScratch,
        )
        .unwrap();
        assert_eq!(out_fast.rewritten_adrp_count, 2);
        assert_eq!(out_fast.stub_bytes.len(), 32);
        let fast_stub1_adrp = u32::from_le_bytes(out_fast.stub_bytes[0..4].try_into().unwrap());
        assert_eq!(
            decode_adrp(stub_base, fast_stub1_adrp),
            Some((9, data_vm + 0x4000))
        );

        let out_ded = rewrite_text_for_shared_code_with_mode(
            &mut code_ded,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::DedicatedReg(27),
        )
        .unwrap();
        assert_eq!(out_ded.rewritten_adrp_count, 2);
        assert_eq!(out_ded.stub_bytes.len(), 24);
        assert_eq!(
            u32::from_le_bytes(out_ded.stub_bytes[4..8].try_into().unwrap()),
            0x8b00_0000 | (27 << 16) | (9 << 5) | 9
        );
    }

    #[test]
    fn data_const_shareability_detection() {
        let text = [(0x18000_0000, 0x1a000_0000)];
        let mut_data = [(0x1e000_0000, 0x1f000_0000)];
        assert!(is_data_const_shareable(
            (0x1c000_0000, 0x1c004_0000),
            &[0x18000_0100, 0x18000_0200],
            &text,
            &mut_data
        ));
        assert!(!is_data_const_shareable(
            (0x1c000_0000, 0x1c004_0000),
            &[0x18000_0100, 0x1e000_0040],
            &text,
            &mut_data
        ));
    }

    #[test]
    fn relocation_domain_classification() {
        let text = [(0x18000_0000, 0x1a000_0000)];
        let data = [(0x1e000_0000, 0x1f000_0000)];
        assert_eq!(
            classify_relocation_target(0x18000_1234, &text, &data),
            RelocationDomain::SharedText
        );
        assert_eq!(
            classify_relocation_target(0x1e000_0080, &text, &data),
            RelocationDomain::PrivateData
        );
        assert_eq!(
            classify_relocation_target(0x20000_0000, &text, &data),
            RelocationDomain::External
        );
    }

    #[test]
    fn multi_segment_dual_domain_classification_and_compaction() {
        // Model a multi-subcache iOS 27 layout with 2 sparse .dylddata groups,
        // __TEXT, __OBJC_RO, __DATA_CONST (mixed shareable & private pages),
        // __DATA, and __AUTH.
        let base = 0x1_8000_0000u64;
        let segments = vec![
            CacheSegmentSpan {
                start: base,
                end: base + 0x0800_0000, // 128 MiB __TEXT
                kind: CacheSegmentKind::Text,
            },
            CacheSegmentSpan {
                start: base + 0x0800_0000,
                end: base + 0x0810_0000, // 1 MiB __OBJC_RO
                kind: CacheSegmentKind::ObjcRo,
            },
            // Group 1 .dylddata at +0x6000_0000
            CacheSegmentSpan {
                start: base + 0x6000_0000,
                end: base + 0x6000_c000, // 3 pages of __DATA_CONST (48 KiB)
                kind: CacheSegmentKind::DataConst,
            },
            CacheSegmentSpan {
                start: base + 0x6000_c000,
                end: base + 0x6001_4000, // 2 pages of __DATA (32 KiB)
                kind: CacheSegmentKind::Data,
            },
            // Group 2 .dylddata far away at +0xe800_0000
            CacheSegmentSpan {
                start: base + 0xe800_0000,
                end: base + 0xe800_8000, // 2 pages of __AUTH (32 KiB)
                kind: CacheSegmentKind::Auth,
            },
        ];

        // Page 0 of __DATA_CONST (+0x6000_0000): rebase only to __TEXT -> shareable
        // Page 1 of __DATA_CONST (+0x6000_4000): rebase to __DATA -> private
        // Page 2 of __DATA_CONST (+0x6000_8000): zero rebases -> shareable
        let data_const_rebases = vec![
            (base + 0x6000_0010, base + 0x1000),
            (base + 0x6000_4020, base + 0x6000_c040),
        ];

        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &segments,
            &data_const_rebases,
            CACHE_PAGE_SIZE,
        );

        // Segment-granularity __DATA_CONST classification: because page 1 of
        // the 48 KiB __DATA_CONST segment points to __DATA, the entire segment
        // stays contiguous in private_data_ranges (zero 16 KiB Swiss-cheese holes).
        assert_eq!(layout.shareable_data_const_ranges.len(), 0);

        // Private ranges: __DATA_CONST (48K) + __DATA (32K) + __AUTH (32K) = 112 KiB compacted!
        assert_eq!(layout.private_data_ranges.len(), 3);
        assert_eq!(layout.private_data_span, 0x1_c000);
        assert_eq!(layout.private_data_ranges[0].compact_offset, 0x0);
        assert_eq!(layout.private_data_ranges[1].compact_offset, 0xc000);
        assert_eq!(layout.private_data_ranges[2].compact_offset, 0x1_4000);

        // Domain classification checks
        assert_eq!(
            layout.classify_target(base + 0x2000),
            RelocationDomain::SharedText
        );
        assert_eq!(
            layout.classify_target(base + 0x0800_0100),
            RelocationDomain::SharedText
        );
        assert_eq!(
            layout.classify_target(base + 0x6000_0080), // contiguous private __DATA_CONST page 0
            RelocationDomain::PrivateData
        );
        assert_eq!(
            layout.classify_target(base + 0x6000_4080), // private __DATA_CONST page 1
            RelocationDomain::PrivateData
        );
        assert_eq!(
            layout.classify_target(base + 0xe800_0100), // sparse Group 2 __AUTH
            RelocationDomain::PrivateData
        );
        assert_eq!(
            layout.classify_target(0x3_0000_0000),
            RelocationDomain::External
        );

        // Compaction remapping check: Group 2 __AUTH at +0xe800_0100 maps to
        // nominal_data_base + compact_offset(0x1_4000) + 0x100.
        assert_eq!(
            layout.remap_private_target(base + 0xe800_0100),
            Some(layout.nominal_data_base + 0x1_4100)
        );
        assert_eq!(layout.resolve_private_compact_offset(0xe800_0100), Some(0x1_4100));
    }

    #[test]
    fn chunked_stub_pool_spans_over_128mib_subcaches_with_compaction() {
        // Two __TEXT subcaches separated by >256 MiB (exceeding ARM64 +-128 MiB B range):
        //  Subcache 0: 0x1_8000_0000 .. 0x1_87c0_0000 (124 MiB), gap at 0x1_87c0_0000..0x1_87f0_0000
        //  Subcache 1: 0x1_9800_0000 .. 0x1_9fc0_0000 (124 MiB), gap at 0x1_9fc0_0000..0x1_9ff0_0000
        //  Private __DATA at 0x1_e000_0000 and sparse __AUTH at 0x2_0800_0000
        let base = 0x1_8000_0000u64;
        let sc0_va = base + 0x0010_0000;
        let sc1_va = base + 0x1810_0000; // 384 MiB past sc0!
        let gap0 = (base + 0x07c0_0000, base + 0x07f0_0000);
        let gap1 = (base + 0x1fc0_0000, base + 0x1ff0_0000);
        let data_va = base + 0x6000_0000;
        let auth_va = base + 0x8800_0000;

        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: base + 0x07c0_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: base + 0x1800_0000,
                    end: base + 0x1fc0_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: data_va,
                    end: data_va + 0x10000,
                    kind: CacheSegmentKind::Data,
                },
                CacheSegmentSpan {
                    start: auth_va,
                    end: auth_va + 0x10000,
                    kind: CacheSegmentKind::Auth,
                },
            ],
            &[],
            CACHE_PAGE_SIZE,
        );

        let mut pool = SharedTextStubPool::new(
            vec![gap0, gap1],
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::SafeSpill,
            16,
        )
        .unwrap();

        // Subcache 0 code: ADRP x8 -> data_va + 0x4000
        let mut sc0_code = encode_adrp(8, sc0_va, data_va + 0x4000)
            .unwrap()
            .to_le_bytes()
            .to_vec();
        // Subcache 1 code: ADRP x9 -> auth_va + 0x4000 (384 MiB away from gap0!)
        let mut sc1_code = encode_adrp(9, sc1_va, auth_va + 0x4000)
            .unwrap()
            .to_le_bytes()
            .to_vec();

        let s0 = rewrite_text_chunked(&mut sc0_code, sc0_va, &layout, &mut pool).unwrap();
        let s1 = rewrite_text_chunked(&mut sc1_code, sc1_va, &layout, &mut pool).unwrap();
        assert_eq!(s0.rewritten_adrp_count, 1);
        assert_eq!(s1.rewritten_adrp_count, 1);

        let chunks = pool.into_chunks();
        assert_eq!(chunks.len(), 2, "must allocate separate stub chunks per subcache");
        assert!(chunks[0].vmaddr >= gap0.0 && chunks[0].vmaddr < gap0.1);
        assert!(chunks[1].vmaddr >= gap1.0 && chunks[1].vmaddr < gap1.1);

        // Verify both branches land in their respective chunks within +-120 MiB
        let b0 = u32::from_le_bytes(sc0_code[0..4].try_into().unwrap());
        let b1 = u32::from_le_bytes(sc1_code[0..4].try_into().unwrap());
        let stub0_va = decode_b_target(sc0_va, b0).unwrap();
        let stub1_va = decode_b_target(sc1_va, b1).unwrap();
        assert!(stub0_va >= chunks[0].vmaddr && stub0_va < chunks[0].vmaddr + chunks[0].next_offset as u64);
        assert!(stub1_va >= chunks[1].vmaddr && stub1_va < chunks[1].vmaddr + chunks[1].next_offset as u64);

        // Verify stub in chunk 1 targets compacted nominal VA for auth_va + 0x4000
        let expected_compacted = layout.remap_private_target(auth_va + 0x4000).unwrap();
        assert_eq!(expected_compacted, layout.nominal_data_base + 0x1_4000);
        let stub1_off = (stub1_va - chunks[1].vmaddr) as usize;
        let stub1_adrp = u32::from_le_bytes(chunks[1].bytes[stub1_off + 4..stub1_off + 8].try_into().unwrap());
        assert_eq!(
            decode_adrp(stub1_va + 4, stub1_adrp),
            Some((9, expected_compacted))
        );
    }

    #[test]
    fn objc_relative_method_list_audit_detects_shared_and_cross_domain() {
        let base = 0x1_8000_0000u64;
        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: base + 0x0100_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: base + 0x0100_0000,
                    end: base + 0x0120_0000,
                    kind: CacheSegmentKind::ObjcRo,
                },
                CacheSegmentSpan {
                    start: base + 0x0200_0000,
                    end: base + 0x0210_0000,
                    kind: CacheSegmentKind::Data,
                },
            ],
            &[],
            CACHE_PAGE_SIZE,
        );

        let sec_va = base + 0x0010_0000;
        let mut buf = Vec::new();
        // Relative + direct selector method list (flags = 0xc000_0000 | 12), count = 2
        buf.extend_from_slice(&(0xc000_000cu32).to_le_bytes());
        buf.extend_from_slice(&(2u32).to_le_bytes());

        // Method 0: name in __OBJC_RO, types in __OBJC_RO, imp in __TEXT (all SharedText)
        let m0_va = sec_va + 8;
        let name0_rel = ((base + 0x0100_0100) as i64 - m0_va as i64) as i32;
        let types0_rel = ((base + 0x0100_0200) as i64 - (m0_va + 4) as i64) as i32;
        let imp0_rel = ((base + 0x0001_0000) as i64 - (m0_va + 8) as i64) as i32;
        buf.extend_from_slice(&name0_rel.to_le_bytes());
        buf.extend_from_slice(&types0_rel.to_le_bytes());
        buf.extend_from_slice(&imp0_rel.to_le_bytes());

        // Method 1: imp unexpectedly points into PrivateData (__DATA)
        let m1_va = sec_va + 20;
        let name1_rel = ((base + 0x0100_0140) as i64 - m1_va as i64) as i32;
        let types1_rel = ((base + 0x0100_0240) as i64 - (m1_va + 4) as i64) as i32;
        let imp1_rel = ((base + 0x0200_0080) as i64 - (m1_va + 8) as i64) as i32;
        buf.extend_from_slice(&name1_rel.to_le_bytes());
        buf.extend_from_slice(&types1_rel.to_le_bytes());
        buf.extend_from_slice(&imp1_rel.to_le_bytes());

        let report = audit_objc_methlist_section(&buf, sec_va, &layout);
        assert_eq!(report.method_lists, 1);
        assert_eq!(report.relative_method_lists, 1);
        assert_eq!(report.direct_selector_lists, 1);
        assert_eq!(report.total_methods, 2);
        assert_eq!(report.intra_shared_text_refs, 5);
        assert_eq!(report.cross_domain_private_refs, 1);
        assert_eq!(report.sample_private_refs, vec![base + 0x0200_0080]);
    }

    #[test]
    fn swift_relative_indirectable_pointer_and_conformance_audit() {
        let base = 0x1_8000_0000u64;
        let text_end = base + 0x0100_0000;
        let auth_const_va = base + 0x0200_0000;
        let auth_va = base + 0x0300_0000;

        // __AUTH_CONST page 0 has a rebase to __TEXT (shareable) and page 1 has
        // a rebase to __AUTH (private).
        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: text_end,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: auth_const_va,
                    end: auth_const_va + 0x8000,
                    kind: CacheSegmentKind::AuthConst,
                },
                CacheSegmentSpan {
                    start: auth_va,
                    end: auth_va + 0x8000,
                    kind: CacheSegmentKind::Auth,
                },
            ],
            &[
                (auth_const_va + 0x10, base + 0x2000),
                (auth_const_va + 0x4010, auth_va + 0x100),
            ],
            CACHE_PAGE_SIZE,
        );

        // Synthetic __swift5_proto section pointing to a conformance descriptor in __TEXT:
        //  - proto_ref (bit 0 = 1, indirect GOT) -> auth_const_va + 0x10 (GOT holds __TEXT ptr)
        //  - type_ref  (TypeReferenceKind=1, indirect) -> auth_const_va + 0x4010 (GOT holds __AUTH ptr)
        //  - witness_pat (direct) -> auth_va + 0x200 (mutable __AUTH!)
        let sec_va = base + 0x0020_0000;
        let desc_va = base + 0x0020_1000;
        let entry_rel = (desc_va as i64 - sec_va as i64) as i32;
        let sec_bytes = entry_rel.to_le_bytes().to_vec();

        let proto_rel = (((auth_const_va + 0x10) as i64 - desc_va as i64) as i32) | 1;
        let type_rel = ((auth_const_va + 0x4010) as i64 - (desc_va + 4) as i64) as i32;
        let witness_rel = ((auth_va + 0x200) as i64 - (desc_va + 8) as i64) as i32;
        let flags: u32 = 1 << 3; // TypeReferenceKind::IndirectTypeDescriptor

        let mut desc_bytes = Vec::new();
        desc_bytes.extend_from_slice(&proto_rel.to_le_bytes());
        desc_bytes.extend_from_slice(&type_rel.to_le_bytes());
        desc_bytes.extend_from_slice(&witness_rel.to_le_bytes());
        desc_bytes.extend_from_slice(&flags.to_le_bytes());

        let (decoded_proto, is_ind) = decode_swift_relative_indirectable(desc_va, proto_rel);
        assert!(is_ind);
        assert_eq!(decoded_proto, auth_const_va + 0x10);

        let report = audit_swift5_section("__swift5_proto", &sec_bytes, sec_va, &layout, |va, len| {
            if va == desc_va && len == 16 {
                Some(desc_bytes.clone())
            } else if va == auth_const_va + 0x10 && len == 8 {
                Some((base + 0x2000).to_le_bytes().to_vec())
            } else if va == auth_const_va + 0x4010 && len == 8 {
                Some((auth_va + 0x100).to_le_bytes().to_vec())
            } else {
                None
            }
        });

        assert_eq!(report.sections_audited, 1);
        assert_eq!(report.total_relative_pointers, 4); // entry + proto + type + witness
        assert_eq!(report.intra_shared_text_refs, 1); // entry -> desc_va in __TEXT
        assert_eq!(report.got_data_const_refs, 2); // proto_ref + type_ref in __AUTH_CONST
        assert_eq!(report.got_data_const_to_shared_text, 1);
        assert_eq!(report.got_data_const_to_private_data, 1);
        assert_eq!(report.cross_domain_private_refs, 1); // witness_pat -> __AUTH
        assert!(report.requires_ro_const_mirror);
        assert_eq!(report.sample_private_refs, vec![auth_va + 0x200]);
    }

    fn decode_bl_target(pc: u64, word: u32) -> Option<u64> {
        if (word & 0xfc00_0000) != 0x9400_0000 {
            return None;
        }
        let imm26 = ((word & 0x03ff_ffff) as i32) << 6 >> 6;
        pc.checked_add_signed((imm26 as i64) * 4)
    }

    #[test]
    fn adrp_instruction_patterns_and_domain_filtering() {
        let base = 0x1_8000_0000u64;
        let text_va = base + 0x0001_0000;
        let data_const_va = base + 0x0100_0000;
        let data_va = base + 0x0200_0000;
        let gap = (base + 0x0080_0000, base + 0x00c0_0000);

        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: base + 0x0080_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: data_const_va,
                    end: data_const_va + 0x8000,
                    kind: CacheSegmentKind::DataConst,
                },
                CacheSegmentSpan {
                    start: data_va,
                    end: data_va + 0x1_0000,
                    kind: CacheSegmentKind::Data,
                },
            ],
            // Put one private rebase in __DATA_CONST so the whole segment stays PrivateData
            &[(data_const_va + 0x10, data_va + 0x100)],
            CACHE_PAGE_SIZE,
        );

        let mut insns: Vec<u32> = Vec::new();
        let mut expected_rewritten: Vec<(usize, u8, u64)> = Vec::new();
        let mut push_adrp = |rd: u8, target_page: u64, expect_rewrite: bool, follower: u32| {
            let idx = insns.len();
            let pc = text_va + (idx as u64) * 4;
            insns.push(encode_adrp(rd, pc, target_page).unwrap());
            insns.push(follower);
            if expect_rewrite {
                expected_rewritten.push((idx, rd, target_page));
            }
        };

        // 0: ADRP targeting __TEXT (must NOT be rewritten)
        push_adrp(8, base + 0x4000, false, 0x9100_4108); // ADD x8, x8, #0x10
        // 1: ADRP + ADD targeting __DATA
        push_adrp(8, data_va + 0x4000, true, 0x9101_0108); // ADD x8, x8, #0x40
        // 2: ADRP + LDR 64-bit targeting __DATA
        push_adrp(9, data_va + 0x4000, true, 0xf940_0529); // LDR x9, [x9, #8]
        // 3: ADRP + LDR 32-bit targeting __DATA
        push_adrp(10, data_va + 0x4000, true, 0xb940_054a); // LDR w10, [x10, #4]
        // 4: ADRP + LDR float (S/D) and vector (Q) targeting __DATA_CONST
        push_adrp(11, data_const_va, true, 0xbd40_0560); // LDR s0, [x11, #4]
        push_adrp(12, data_const_va, true, 0xfd40_0581); // LDR d1, [x12, #8]
        push_adrp(13, data_const_va, true, 0x3dc0_05a2); // LDR q2, [x13, #16]
        // 5: ADRP + STR targeting __DATA
        push_adrp(14, data_va + 0x8000, true, 0xf900_05c0); // STR x0, [x14, #8]
        // 6: ADRP + LDRSW / LDRB / LDRH targeting __DATA
        push_adrp(15, data_va + 0x8000, true, 0xb980_05e1); // LDRSW x1, [x15, #4]
        push_adrp(16, data_va + 0x8000, true, 0x3940_0602); // LDRB w2, [x16, #1]
        push_adrp(17, data_va + 0x8000, true, 0x7940_0623); // LDRH w3, [x17, #2]
        // 7: ADRP followed by non-paired branch / register redefinition
        push_adrp(19, data_va + 0x4000, true, 0x1400_0001); // B +4
        push_adrp(20, data_va + 0x4000, true, 0xd280_0014); // MOV x20, #0

        let orig_insns = insns.clone();
        let mut bytes: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut pool = SharedTextStubPool::new(
            vec![gap],
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::SafeSpill,
            16,
        )
        .unwrap();

        let stats = rewrite_text_chunked(&mut bytes, text_va, &layout, &mut pool).unwrap();
        assert_eq!(stats.rewritten_adrp_count, expected_rewritten.len());

        // __TEXT ADRP and all follower instructions must be untouched.
        assert_eq!(
            u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            orig_insns[0],
            "__TEXT ADRP must not be rewritten"
        );
        for pair_idx in 0..(orig_insns.len() / 2) {
            let f_off = (pair_idx * 2 + 1) * 4;
            let got = u32::from_le_bytes(bytes[f_off..f_off + 4].try_into().unwrap());
            assert_eq!(got, orig_insns[pair_idx * 2 + 1], "follower insn {pair_idx} corrupted");
        }

        // Disassembly self-check: every rewritten ADRP branches into a valid stub chunk
        // that computes the compacted target page and returns cleanly to site_pc + 4.
        let chunks = pool.chunks();
        assert!(!chunks.is_empty());
        for (idx, rd, orig_target) in expected_rewritten {
            let site_pc = text_va + (idx as u64) * 4;
            let word = u32::from_le_bytes(bytes[idx * 4..idx * 4 + 4].try_into().unwrap());
            let stub_va = decode_b_target(site_pc, word)
                .or_else(|| decode_bl_target(site_pc, word))
                .expect("rewritten ADRP must be B or BL");
            let chunk = chunks
                .iter()
                .find(|c| stub_va >= c.vmaddr && stub_va < c.vmaddr + c.next_offset as u64)
                .expect("branch target must land inside allocated stub chunk");
            let off = (stub_va - chunk.vmaddr) as usize;
            let expected_compact = layout.remap_private_target(orig_target).unwrap();
            if decode_b_target(site_pc, word).is_some() {
                // SafeSpill B-stub: word[1] is ADRP X<rd>, compacted_page; last word is B (site_pc + 4)
                let stub_sz = SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET)
                    .stub_bytes_for_mode(SharedTextStubMode::SafeSpill);
                assert!(off + stub_sz <= chunk.next_offset);
                let adrp_w = u32::from_le_bytes(chunk.bytes[off + 4..off + 8].try_into().unwrap());
                assert_eq!(decode_adrp(stub_va + 4, adrp_w), Some((rd, expected_compact)));
                let back_w = u32::from_le_bytes(
                    chunk.bytes[off + stub_sz - 4..off + stub_sz]
                        .try_into()
                        .unwrap(),
                );
                assert_eq!(
                    decode_b_target(stub_va + stub_sz as u64 - 4, back_w),
                    Some(site_pc + 4)
                );
            } else {
                // BL dedup stub: 2 words (ADRP + B to RET helper)
                let adrp_w = u32::from_le_bytes(chunk.bytes[off..off + 4].try_into().unwrap());
                assert_eq!(decode_adrp(stub_va, adrp_w), Some((rd, expected_compact)));
            }
        }
    }

    #[test]
    fn stub_and_relptr_helper_machine_code_budgets_all_modes_and_regs() {
        let base = 0x1_8000_0000u64;
        let site_pc = base + 0x0001_0000;
        let target_page = base + 0x0200_0000;
        let gap = (base + 0x0040_0000, base + 0x0080_0000);

        for tls in [
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextTlsSource::AppleTpidrroSlot(63),
        ] {
            for mode in [
                SharedTextStubMode::SafeSpill,
                SharedTextStubMode::FastScratch,
                SharedTextStubMode::DedicatedReg(27),
            ] {
                let mut pool = SharedTextStubPool::new(vec![gap], tls, mode, 8).unwrap();
                let expected_sz = tls.stub_bytes_for_mode(mode);
                for rd in 0u8..30 {
                    if rd == 18 {
                        continue;
                    }
                    if matches!(mode, SharedTextStubMode::DedicatedReg(reg) if reg == rd) {
                        assert!(
                            pool.alloc_adrp_stub(site_pc, rd, target_page).is_err(),
                            "DedicatedReg(rd) must reject ADRP targeting itself"
                        );
                        continue;
                    }
                    let before = pool.total_stub_bytes();
                    let (b_word, stub_pc) = pool.alloc_adrp_stub(site_pc, rd, target_page).unwrap();
                    let after = pool.total_stub_bytes();
                    // First allocation also initializes the chunk's BL helper table;
                    // subsequent allocations grow by exactly expected_sz.
                    if rd > 0 {
                        assert_eq!(after - before, expected_sz);
                    }
                    assert_eq!(decode_b_target(site_pc, b_word), Some(stub_pc));
                }
            }
        }

        // Lock down HELPER_BYTES (52*4 = 208B) across EVERY valid rd (especially rd=16, 17
        // which emit extra STR/LDR X17/X16 = 51 insns = 204B, previously overflowing 48*4).
        let (tls_imm, is_macos) =
            validate_tls_source(SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET))
                .unwrap();
        let mut chunk = SharedTextStubChunk::new(
            gap.0,
            0x4_0000,
            tls_imm,
            is_macos,
            SharedTextStubMode::SafeSpill,
        );
        assert!(chunk.ensure_relptr_helper(18).is_none());
        assert!(chunk.ensure_relptr_helper(30).is_none());
        assert!(chunk.ensure_relptr_helper(31).is_none());
        for rd in 0u8..30 {
            if rd == 18 {
                continue;
            }
            let before = chunk.next_offset;
            let va = chunk
                .ensure_relptr_helper(rd)
                .unwrap_or_else(|| panic!("ensure_relptr_helper failed for rd={rd}"));
            let emitted = chunk.next_offset - before;
            assert!(
                emitted > 0 && emitted <= 52 * 4,
                "rd={rd} helper emitted {emitted} bytes > 208B budget"
            );
            assert_eq!(va, chunk.vmaddr + before as u64);
            let last_word = u32::from_le_bytes(
                chunk.bytes[chunk.next_offset - 4..chunk.next_offset]
                    .try_into()
                    .unwrap(),
            );
            assert_eq!(last_word, 0xd65f_03c0, "rd={rd} helper must end with RET");
            // Second call must return cached VA without emitting more bytes.
            assert_eq!(chunk.ensure_relptr_helper(rd), Some(va));
            assert_eq!(chunk.next_offset, before + emitted);
        }
    }

    #[test]
    fn rewrite_relptrs_chunked_disassembly_and_edge_cases() {
        let base = 0x1_8000_0000u64;
        let text_va = base + 0x0001_0000;
        let gap = (base + 0x0040_0000, base + 0x0080_0000);

        let insns: Vec<u32> = vec![
            // Case 1: LDRSW x8, [x0, #4]; ADD x9, x0, x8  -> rewrite idx 1 (rd=9)
            0xb980_0408,
            0x8b08_0009,
            // Case 2: LDURSW x16, [x1, #-8]; ADD x16, x1, x16 -> rewrite idx 3 (rd=16, max helper size)
            0xb89f_8030,
            0x8b10_0030,
            // Case 3: LDRSW x17, [x2]; ADD x17, x2, x17 -> rewrite idx 5 (rd=17, max helper size)
            0xb980_0051,
            0x8b11_0051,
            // Case 4: LDRSW x8, [x0]; ADD x18, x0, x8 -> rd=18 MUST NOT be rewritten
            0xb980_0008,
            0x8b08_0012,
            // Case 5: LDRSW x10, [x3]; 7 NOPs; ADD x11, x3, x10 -> distance > 6, MUST NOT be rewritten
            0xb980_006a,
            0xd503_201f,
            0xd503_201f,
            0xd503_201f,
            0xd503_201f,
            0xd503_201f,
            0xd503_201f,
            0xd503_201f,
            0x8b0a_006b,
            // Case 6: Swift RelativeIndirectablePointer::get() pattern:
            //   LDRSW x8, [x0]; CBZ w8, +0x44; AND x9, x8, #~1; ADD x17, x9, x0 -> rewrite idx 20 (rd=17)
            0xb980_0008,
            0x3400_0228,
            0x927f_f909,
            0x8b00_0131,
        ];
        let mut bytes: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut pool = SharedTextStubPool::new(
            vec![gap],
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::SafeSpill,
            8,
        )
        .unwrap();

        let (rewritten, _b_fallback) = rewrite_relptrs_chunked(&mut bytes, text_va, &mut pool).unwrap();
        assert_eq!(rewritten, 4, "expected exactly 4 relptr ADD sites rewritten (including AND-masked indirectable)");

        // Verify rd=18 and out-of-window ADD were NOT rewritten
        assert_eq!(u32::from_le_bytes(bytes[7 * 4..8 * 4].try_into().unwrap()), insns[7]);
        assert_eq!(u32::from_le_bytes(bytes[16 * 4..17 * 4].try_into().unwrap()), insns[16]);

        // Disassemble each rewritten site: B -> stub [orig_add, STR x30, BL helper, LDR x30, B site+4]
        let chunks = pool.chunks();
        for &(idx, expected_rd) in &[(1usize, 9u8), (3usize, 16u8), (5usize, 17u8), (20usize, 17u8)] {
            let site_pc = text_va + (idx as u64) * 4;
            let b_word = u32::from_le_bytes(bytes[idx * 4..idx * 4 + 4].try_into().unwrap());
            let stub_va = decode_b_target(site_pc, b_word).expect("site must be rewritten to B");
            let chunk = chunks
                .iter()
                .find(|c| stub_va >= c.vmaddr && stub_va < c.vmaddr + c.next_offset as u64)
                .expect("relptr stub must lie in chunk");
            let off = (stub_va - chunk.vmaddr) as usize;
            let w0 = u32::from_le_bytes(chunk.bytes[off..off + 4].try_into().unwrap());
            let w1 = u32::from_le_bytes(chunk.bytes[off + 4..off + 8].try_into().unwrap());
            let w2 = u32::from_le_bytes(chunk.bytes[off + 8..off + 12].try_into().unwrap());
            let w3 = u32::from_le_bytes(chunk.bytes[off + 12..off + 16].try_into().unwrap());
            let w4 = u32::from_le_bytes(chunk.bytes[off + 16..off + 20].try_into().unwrap());
            assert_eq!(w0, insns[idx], "stub must preserve original ADD instruction");
            assert_eq!(w1, 0xf81f_0ffe, "stub[1] must spill X30");
            let helper_va = decode_bl_target(stub_va + 8, w2).expect("stub[2] must be BL helper");
            assert_eq!(helper_va, chunk.relptr_helper_vas[expected_rd as usize]);
            assert_eq!(w3, 0xf841_07fe, "stub[3] must restore X30");
            assert_eq!(
                decode_b_target(stub_va + 16, w4),
                Some(site_pc + 4),
                "stub[4] must return to site_pc + 4"
            );
        }
    }

    #[test]
    fn swift_and_objc_negative_offset_and_zero_sentinel_audit() {
        let base = 0x1_8000_0000u64;
        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: base + 0x0100_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: base + 0x0200_0000,
                    end: base + 0x0210_0000,
                    kind: CacheSegmentKind::Data,
                },
            ],
            &[],
            CACHE_PAGE_SIZE,
        );

        // Negative relative offset in __swift5_types pointing backward into __TEXT,
        // plus a zero sentinel (0) that must be ignored rather than treated as cross-domain.
        let sec_va = base + 0x0040_0000;
        let neg_target = base + 0x0010_0000;
        let neg_rel = (neg_target as i64 - sec_va as i64) as i32;
        assert!(neg_rel < 0);
        let mut sec_bytes = Vec::new();
        sec_bytes.extend_from_slice(&neg_rel.to_le_bytes());
        sec_bytes.extend_from_slice(&0i32.to_le_bytes()); // null sentinel

        let report = audit_swift5_section("__swift5_types", &sec_bytes, sec_va, &layout, |_, _| None);
        assert_eq!(report.sections_audited, 1);
        assert_eq!(report.total_relative_pointers, 1);
        assert_eq!(report.intra_shared_text_refs, 1);
        assert_eq!(report.cross_domain_private_refs, 0);
    }

    #[test]
    fn compact_arg_normalize_stub_encoding_and_pc_rel_rejection() {
        let base = 0x1_8000_0000u64;
        let site_pc = base + 0x0001_0000;
        let gap = (base + 0x0040_0000, base + 0x0080_0000);
        let mut pool = SharedTextStubPool::new(
            vec![gap],
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::SafeSpill,
            8,
        )
        .unwrap();

        // Must reject PC-relative first instruction (ADRP) and arg_reg > 3
        let adrp = encode_adrp(8, site_pc, base + 0x2000_0000).unwrap();
        assert!(pool.alloc_compact_arg_normalize_stub(site_pc, adrp, 1).is_err());
        assert!(pool.alloc_compact_arg_normalize_stub(site_pc, 0xd503_201f, 4).is_err());

        // Valid NOP entry (stripped PACIBSP) for x1 (metadataType)
        let (site_b, stub_pc) = pool
            .alloc_compact_arg_normalize_stub(site_pc, 0xd503_201f, 1)
            .unwrap();
        assert_eq!(decode_b_target(site_pc, site_b), Some(stub_pc));
        let chunk = &pool.chunks()[0];
        let off = (stub_pc - chunk.vmaddr) as usize;
        let w = |i: usize| u32::from_le_bytes(chunk.bytes[off + i * 4..off + i * 4 + 4].try_into().unwrap());
        assert_eq!(w(0), 0xb400_01a1); // cbz x1, +13
        assert_eq!(w(4), 0xaa01_03e0); // mov x0, x1
        assert_eq!(w(5), 0xf947_f641); // ldr x1, [x18, #0xfe8]
        assert_eq!(w(6), 0xf947_ea50); // ldr x16, [x18, #0xfd0]
        assert_eq!(w(8), 0xd63f_0200); // blr x16
        assert_eq!(w(9), 0xf900_07e0); // str x0, [sp, #8]
        assert_eq!(w(13), 0xd503_201f); // orig NOP
        assert_eq!(decode_b_target(stub_pc + 14 * 4, w(14)), Some(site_pc + 4));

        // Chained B entry (e.g. ADRP already rewritten to B <adrp_stub>)
        let adrp_stub_va = gap.0 + 0x2000;
        let orig_b = encode_b(site_pc + 8, adrp_stub_va).unwrap();
        let (site_b2, stub_pc2) = pool
            .alloc_compact_arg_normalize_stub(site_pc + 8, orig_b, 1)
            .unwrap();
        assert_eq!(decode_b_target(site_pc + 8, site_b2), Some(stub_pc2));
        let off2 = (stub_pc2 - pool.chunks()[0].vmaddr) as usize;
        let chain_w = u32::from_le_bytes(
            pool.chunks()[0].bytes[off2 + 13 * 4..off2 + 14 * 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(decode_b_target(stub_pc2 + 13 * 4, chain_w), Some(adrp_stub_va));
    }

    #[test]
    fn nominal_arg_to_compact_stub_encoding_and_pc_rel_rejection() {
        let base = 0x1_8000_0000u64;
        let site_pc = base + 0x10_0000;
        let gap = (base + 0x20_0000, base + 0x24_0000);
        let mut pool = SharedTextStubPool::new(
            vec![gap],
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::SafeSpill,
            8,
        )
        .unwrap();

        let adrp = encode_adrp(8, site_pc, base + 0x2000_0000).unwrap();
        assert!(pool.alloc_nominal_arg_to_compact_stub(site_pc, adrp, 0).is_err());
        assert!(pool.alloc_nominal_arg_to_compact_stub(site_pc, 0xd503_201f, 16).is_err());

        // Valid entry for x0 (`swift_getTypeContextDescriptor` / Pattern A/B)
        let (site_b, stub_pc) = pool
            .alloc_nominal_arg_to_compact_stub(site_pc, 0xd503_201f, 0)
            .unwrap();
        assert_eq!(decode_b_target(site_pc, site_b), Some(stub_pc));
        let chunk = &pool.chunks()[0];
        let off = (stub_pc - chunk.vmaddr) as usize;
        let w = |i: usize| u32::from_le_bytes(chunk.bytes[off + i * 4..off + i * 4 + 4].try_into().unwrap());
        assert_eq!(w(0), 0xf947_ee50); // ldr x16, [x18, #0xfd8]
        assert_eq!(w(1), 0xcb10_0010); // sub x16, x0, x16
        assert_eq!(w(2), 0xf947_f251); // ldr x17, [x18, #0xfe0]
        assert_eq!(w(3), 0xeb11_021f); // cmp x16, x17
        assert_eq!(w(4), 0x5400_0322); // b.hs +25 -> word 29
        assert_eq!(w(5), 0xa9b7_07e0); // stp x0, x1, [sp, #-144]!
        assert_eq!(w(9), 0xa904_27e8); // stp x8, x9, [sp, #64]
        assert_eq!(w(14), 0xaa00_03e0); // mov x0, x0
        assert_eq!(w(15), 0xf947_f641); // ldr x1, [x18, #0xfe8]
        assert_eq!(w(16), 0xf947_fe50); // ldr x16, [x18, #0xff8]
        assert_eq!(w(18), 0xd63f_0200); // blr x16
        assert_eq!(w(19), 0xf900_03e0); // str x0, [sp, #0]
        assert_eq!(w(28), 0xa8c9_07e0); // ldp x0, x1, [sp], #144
        assert_eq!(w(29), 0xd503_201f); // orig NOP
        assert_eq!(decode_b_target(stub_pc + 30 * 4, w(30)), Some(site_pc + 4));

        // Valid mid-function site for x8 (Pattern C `ldr x8, [x8]` in libobjc)
        let (site_b8, stub_pc8) = pool
            .alloc_nominal_arg_to_compact_stub(site_pc + 8, 0xf940_0108, 8)
            .unwrap();
        assert_eq!(decode_b_target(site_pc + 8, site_b8), Some(stub_pc8));
        let chunk = &pool.chunks()[0];
        let off8 = (stub_pc8 - chunk.vmaddr) as usize;
        let w8 = |i: usize| u32::from_le_bytes(chunk.bytes[off8 + i * 4..off8 + i * 4 + 4].try_into().unwrap());
        assert_eq!(w8(1), 0xcb10_0110); // sub x16, x8, x16
        assert_eq!(w8(14), 0xaa08_03e0); // mov x0, x8
        assert_eq!(w8(19), 0xf900_23e0); // str x0, [sp, #64]
        assert_eq!(w8(29), 0xf940_0108); // orig ldr x8, [x8]
    }
}
