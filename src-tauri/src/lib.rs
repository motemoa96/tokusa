//! Shared by the app and by `tokusa-statusline`, the small program that Claude Code calls.
//! Nothing in here opens a window, a network connection or a file of Claude Code.

pub mod claude_limits;
pub mod local_paths;
pub mod settings_file;
pub mod statusline_forward;
