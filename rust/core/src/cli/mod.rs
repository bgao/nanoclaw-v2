//! The `ncl` command line: arguments, wire frames and output.
mod args;
mod client;
mod format;
mod frame;
mod help;
mod stdin_json;
mod tasks_table;

pub use args::{ParsedArgv, normalize_args, parse_argv};
pub use client::{format_transport_error, send_frame};
pub use format::{FormatMode, format_response, localize_iso_timestamps};
pub use frame::{CallerContext, ErrorCode, FrameError, RequestFrame, ResponseFrame};
pub use help::{ColumnDef, ColumnType, flag_name, indent, summary_line};
pub use stdin_json::{MAX_STDIN_JSON_BYTES, StdinJsonInputError, read_stdin_json_args};
pub use tasks_table::format_tasks_table;
