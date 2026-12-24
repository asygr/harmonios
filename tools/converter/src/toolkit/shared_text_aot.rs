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
use std::collections::BTreeMap;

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

        // Classify each __DATA_CONST / __AUTH_CONST span at page granularity.
        for seg in segments {
            if seg.end <= seg.start || !seg.kind.is_const_data() || seg.start < global_text_base {
                continue;
            }
            let mut cursor = seg.start;
            while cursor < seg.end {
                let next = (cursor + page).min(seg.end);
                let page_va = cursor & !(page - 1);
                let is_private = private_pages.contains(&page_va);
                let rel_s = cursor - global_text_base;
                let rel_e = next - global_text_base;
                if is_private {
                    raw_private.push((rel_s, rel_e, seg.kind));
                } else {
                    raw_shareable.push((rel_s, rel_e, seg.kind));
                }
                cursor = next;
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
        }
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

    fn alloc_chunk_near(&mut self, site_pc: u64, preferred_sizes: &[u64]) -> Option<usize> {
        if self.chunks.len() >= self.max_chunks {
            return None;
        }
        for &sz in preferred_sizes {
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
                    let (site_branch, _stub_pc) =
                        if rd != 30 && is_x30_dead_after_adrp(text_bytes, idx) {
                            pool.alloc_adrp_bl_stub(pc, rd, effective_target)?
                        } else {
                            pool.alloc_adrp_stub(pc, rd, effective_target)?
                        };
                    text_bytes[off..off + 4].copy_from_slice(&site_branch.to_le_bytes());
                    stats.rewritten_adrp_count += 1;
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

        // Shareable __DATA_CONST should have page 0 and page 2 (2 ranges)
        assert_eq!(layout.shareable_data_const_ranges.len(), 2);
        assert_eq!(layout.shareable_data_const_ranges[0].start, 0x6000_0000);
        assert_eq!(layout.shareable_data_const_ranges[0].end, 0x6000_4000);
        assert_eq!(layout.shareable_data_const_ranges[1].start, 0x6000_8000);
        assert_eq!(layout.shareable_data_const_ranges[1].end, 0x6000_c000);

        // Private ranges: page 1 of __DATA_CONST (16K) + __DATA (32K) + __AUTH (32K) = 80 KiB compacted!
        assert_eq!(layout.private_data_ranges.len(), 3);
        assert_eq!(layout.private_data_span, 0x1_4000);
        assert_eq!(layout.private_data_ranges[0].compact_offset, 0x0);
        assert_eq!(layout.private_data_ranges[1].compact_offset, 0x4000);
        assert_eq!(layout.private_data_ranges[2].compact_offset, 0xc000);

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
            layout.classify_target(base + 0x6000_0080), // shareable __DATA_CONST page 0
            RelocationDomain::SharedText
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
        // nominal_data_base + compact_offset(0xc000) + 0x100.
        assert_eq!(
            layout.remap_private_target(base + 0xe800_0100),
            Some(layout.nominal_data_base + 0xc100)
        );
        assert_eq!(layout.resolve_private_compact_offset(0xe800_0100), Some(0xc100));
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
}
