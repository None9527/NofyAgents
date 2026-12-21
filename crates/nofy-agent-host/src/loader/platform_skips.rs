//! The test units of this crate that exist on one kind of machine only, and why.
use nofy_test_support::skip_unless;

#[test]
fn unit_cache_lifecycle() {
    skip_unless(
        nofy_sandbox::supports_cache_maintenance(),
        "cache maintenance",
        "CacheLifecycle::maintenance_lease refuses off Linux, so move/purge/eviction cannot run",
    );
}

#[test]
fn unit_directory_and_local_mount_descriptors() {
    skip_unless(
        nofy_sandbox::platform_supported(),
        "an opened path descriptor for confinement (DirectoryGrant::open, LocalMount::open)",
        "descriptor pinning lives in nofy-sandbox Linux backend; other platforms fail closed via nofy-isolation",
    );
}

#[test]
fn unit_directory_grant_rules() {
    skip_unless(
        cfg!(unix),
        "directory grants on Windows host paths",
        "DirectoryGrant::validate rejects non-canonical Windows roots without prefix support",
    );
}

#[test]
fn unit_runtime_images_sources_and_unload() {
    skip_unless(
        nofy_sandbox::supports_runtime_image_host(),
        "a Linux x86-64 runtime image",
        "ImageManifest::validate accepts only linux images, and the sources, unload and queue tests capture /usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
    );
}

#[test]
fn unit_process_tree_manager() {
    skip_unless(
        nofy_sandbox::platform_supported(),
        "cgroup v2 and namespaces (tree_kill, private_mounts, process_count_limit)",
        "process-tree execution routes through nofy-proc-daemon on Linux; other platforms refuse via nofy_isolation::admit",
    );
}

#[test]
fn unit_fork_ownership_of_leases() {
    skip_unless(
        cfg!(unix),
        "fork(2)",
        "the commit fence, memory control and catalog lock tests fork real children; Windows has no fork",
    );
}

pub(super) fn require_cache_maintenance() -> bool {
    let available = nofy_sandbox::supports_cache_maintenance();
    skip_unless(
        available,
        "cache maintenance",
        "CacheLifecycle requires the Linux backend",
    );
    available
}

pub(super) fn require_runtime_image_fixture() -> bool {
    let available = nofy_sandbox::supports_runtime_image_host();
    skip_unless(
        available,
        "local runtime image fixture",
        "fixture captures the Linux x86-64 dynamic loader",
    );
    available
}
