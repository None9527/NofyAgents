//! Platform filesystem primitives: crash-durable file commits, host path
//! grammar/identity/no-follow opens, and owner-private directory/file boundaries.

#[cfg(not(any(unix, windows)))]
compile_error!("nofy-fs supports Unix and Windows");

pub mod durable;
pub mod path;
pub mod private;
#[cfg(feature = "metadata-storage")]
pub mod storage;

pub use durable::{
    lock_contended, persist_file, persist_new_file, replace_file, sync_directory, sync_file,
};
pub use path::{
    FileIdentity, FileKind, PathError, Syntax, Timestamp, check_normalized_absolute, fold,
    open_no_follow, open_no_follow_nonblocking, parent_checked, pinned_executable_path,
    starts_with, windows_cannot_hold,
};
pub use private::{
    PrivateDirGuard, create_private_dir_all, ensure_private_dir, null_device,
    open_private_lock_file, set_file_mode, verify_private_dir, verify_private_open_file,
};
