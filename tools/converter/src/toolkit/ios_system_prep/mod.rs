//! iOS Full-Simulator Firmware & System Packager (`iossystm` HSP + `ios-root`)
//! plus installer template slimmer/versioner (zero Python, zero Go).

use super::{
    aea_decrypt, build_ioscache_and_data_pack_from_primary, cache, check_cancelled, emit_progress,
    is_cancelled, macho, ota_aea, rootfs_pack,
};

mod config;
mod launchd_staging;
mod patches_registry;
mod rootfs_browser;
mod simulator_prep;
mod tar_shard;
mod templates;
mod unified_build;

#[cfg(test)]
mod tests;

pub use config::{
    is_kept_lproj_dir, should_skip_rootfs_entry, LAUNCHD_CORE_KEEP_LABELS,
    LAUNCHD_DISABLED_LABELS, LAUNCHD_EAGER_LABELS, LAUNCHD_PRUNE_VERSION,
    LAUNCHD_REENABLED_LABELS, ROOTFS_EXTRACT_STAMP_REL, ROOTFS_EXTRACT_VERSION,
    ROOTFS_FULL_UPGRADE_TOKEN, ROOTFS_MANIFEST_FILE,
};
pub use launchd_staging::{
    prepare_ios_data_volume_and_launchd, prune_launchd_cache_and_collect_programs,
};
pub use patches_registry::{
    decode_device_tree_bytes, install_iokit_registry_to_root,
    resolve_quartzcore_windowserver_patches, resolve_quartzcore_windowserver_patches_with_reader,
    QuartzCorePatchSpec,
};
pub use rootfs_browser::{
    extract_incremental_rootfs_from_ipsw, extract_selected_rootfs_from_ipsw_streaming,
    normalize_selected_rootfs_prefixes, should_skip_for_selected_prefixes, IncrementalRootfsResult,
    RootfsBrowser, RootfsTreeEntry, SelectedRootfsBuildResult,
};
pub use simulator_prep::{
    patch_ios_simulator_targets, prepare_ios_simulator_system, validate_tv_firmware,
    PrepareIosSystemOptions, PreparedIosSystemManifest, SystemTargetEntry,
};
pub use tar_shard::{
    pack_directory_with_symlinks_tar, sync_directory_sharded_tars, RootfsShardCallback,
    UnifiedEnvBuildResult,
};
pub use templates::{optimize_installer_hap, slim_and_version_installer_templates};
pub use unified_build::{
    build_iossystm_only_from_ipsw_streaming, build_iossystm_only_from_ipsw_streaming_for_module,
    build_rootfs_only_from_ipsw_streaming, build_rootfs_only_from_ipsw_streaming_for_module,
    build_unified_environment_from_ipsw, build_unified_environment_from_ipsw_streaming,
    build_unified_environment_from_ipsw_streaming_for_module,
};
