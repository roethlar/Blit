mod compare;
mod file_copy;
#[cfg(windows)]
mod windows;

pub use compare::{
    file_needs_copy, file_needs_copy_with_checksum_type, file_needs_copy_with_mode,
    file_needs_copy_with_mode_opened,
};
#[cfg(unix)]
pub(crate) use file_copy::before_a_write_opens;
pub(crate) use file_copy::create_regular_claimed;
#[cfg(target_os = "linux")]
pub(crate) use file_copy::kernel_walk_off;
pub(crate) use file_copy::make_link_within;
#[cfg(unix)]
pub use file_copy::open_to_write;
#[cfg(target_os = "linux")]
pub(crate) use file_copy::openat2_resolving;
pub(crate) use file_copy::resume::finish_step;
#[cfg(test)]
pub(crate) use file_copy::resume::finish_steps_of;
#[cfg(target_os = "linux")]
pub(crate) use file_copy::resume::lies_within;
pub(crate) use file_copy::resume::open_resume_partial_claimed;
#[cfg(unix)]
pub(crate) use file_copy::resume::{
    effective_user, is_link, lead_beneath, resolve_beneath, resolve_destination, Led, Resolved,
};
pub use file_copy::resume::{
    resume_first_window_blocks, resume_next_window_blocks, resume_window_goes_on,
    RESUME_FIRST_WINDOW_BLOCKS, RESUME_KEEP_SHARE, RESUME_MAX_WINDOW_BLOCKS,
    RESUME_MAX_WINDOW_BYTES, RESUME_WINDOW_GROWTH,
};
pub use file_copy::resume::{Place, DEFAULT_BLOCK_SIZE, MAX_BLOCK_SIZE};
#[cfg(all(test, unix))]
pub(crate) use file_copy::resume::{
    AFTER_A_RESOLVE_HOOKS, BEFORE_A_FRESH_PARTIAL_IS_MADE_HOOKS, FRESH_LOOK_FAULTS, RUN_AS,
};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use file_copy::NO_OPENAT2;
pub use file_copy::{
    copy_file, copy_opened, copy_opened_into, mmap_copy_file, open_resume_partial,
    open_resume_partial_held, resume_clone_through, resume_copy_file, resume_copy_from,
    resume_copy_into, resume_copy_through, ResumeCopyOutcome,
};
pub use file_copy::{create_dirs_within, Within};
pub use file_copy::{create_regular, create_regular_within, open_regular, open_to_read};
#[cfg(all(test, unix))]
pub(crate) use file_copy::{
    exchange_for_a_link_before_the_write_opens, kernel_walk_switched, BEFORE_A_WRITE_OPENS,
    EACH_WAY,
};
#[cfg(unix)]
pub use file_copy::{fresh_partial, fresh_partial_ready, make_partial_private};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use file_copy::{
    LinkMakingRefused, BEFORE_A_LINK_IS_MADE, DEVICE_SAYS, FILESYSTEM_SAYS,
};
#[cfg(windows)]
pub use windows::windows_copyfile;
