//! Widgets. Each one is a pure function of [`App`] state, which is what lets the whole interface
//! be asserted against a `TestBackend` buffer without a terminal.

pub mod conversation;
pub mod details;
pub mod image;
pub mod indent;
pub mod markdown;
pub mod panels;
pub mod payload;
pub mod picker;
pub mod preview;
pub mod welcome;

pub use conversation::{conversation, extract_file_path};
pub use details::details_panel;
pub use panels::{
    APPROVAL_ACTIONS, OverlayClick, approval_panel_height, bots_panel, hive_panel, notice_toast,
    overlay, selection_overlay, session_tabs, shortcuts, status_bar, suggestions_popup,
};
pub use payload::{ACTIVITY_SECTION, push_row};
pub use picker::{
    Picker, PickerBody, PickerItem, PickerKind, Verb, picker_body, picker_title, wanted_width,
};
pub use preview::{PREVIEW_LINES, preview_lines, preview_text};
