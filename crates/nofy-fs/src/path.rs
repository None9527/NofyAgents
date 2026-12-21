//! Paths and files as the host sees them.
//!
//! The kernel reasons about locations and files in many places: is this path
//! absolute and spelled one way, does this name exist on every platform, is this
//! still the file I checked, can I open it without being redirected. Each
//! platform answers differently, and this module is the one place that says how:
//!
//! - **Path syntax** ([`Syntax`], [`check_normalized_absolute`], [`starts_with`]):
//!   `/` roots on Unix; drives, UNC shares and `\\?\` prefixes on Windows. The
//!   rules are functions of the text and a syntax, so the Windows rules are
//!   tested on every platform.
//! - **Names** ([`windows_cannot_hold`], [`fold`]): a name Windows cannot hold
//!   is refused everywhere, because state and packages move between machines.
//! - **File identity** ([`FileIdentity`]): device, inode and the two times on
//!   Unix; volume serial number, file index and the two times on Windows.
//! - **Opening without following** ([`open_no_follow`]): `O_NOFOLLOW | O_CLOEXEC`
//!   on Unix; `FILE_FLAG_OPEN_REPARSE_POINT` plus a check of the handle on
//!   Windows.
//!
//! Not here: package paths (always POSIX relative, whatever the host) and JSON
//! Pointers (which start with `/` as protocol syntax). Neither is a host path.

mod beneath;
mod identity;
mod open;
mod syntax;
#[cfg(windows)]
mod windows;

pub use beneath::open_single_link_file_beneath;
pub use identity::{FileIdentity, FileKind, Timestamp};
pub use open::{open_no_follow, open_no_follow_nonblocking, pinned_executable_path};
pub use syntax::{
    PathError, Syntax, check_normalized_absolute, fold, starts_with, windows_cannot_hold,
};

/// Return the parent directory of `path`, or an `InvalidInput` error if `path`
/// has no parent (such as a filesystem root or an empty path).
pub fn parent_checked(path: &std::path::Path) -> std::io::Result<&std::path::Path> {
    path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", path.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::parent_checked;
    use std::path::Path;

    #[test]
    fn parent_checked_returns_parent_or_invalid_input() {
        assert_eq!(
            parent_checked(Path::new("/a/b")).expect("parent"),
            Path::new("/a")
        );
        let root_err = parent_checked(Path::new("/")).expect_err("root has no parent");
        assert_eq!(root_err.kind(), std::io::ErrorKind::InvalidInput);
        let empty_err = parent_checked(Path::new("")).expect_err("empty has no parent");
        assert_eq!(empty_err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
