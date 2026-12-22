//! Platform-specific link setup for host loader tests only.
use std::path::Path;

/// Create a file symlink for a fixture, or explicitly report an unavailable
/// Windows link privilege. Other errors are fixture failures, not skips.
pub(super) fn file_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(target, link);
    link_or_skip(result)
}

/// Create a directory symlink for a fixture, with the same privilege rule.
pub(super) fn directory_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(target, link);
    link_or_skip(result)
}

fn link_or_skip(result: std::io::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(1314) => {
            nofy_test_support::skip(
                "symbolic link creation",
                "Windows account lacks link privilege",
            );
            false
        }
        Err(error) => panic!("create fixture symbolic link: {error}"),
    }
}
