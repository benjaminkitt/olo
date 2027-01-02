//! The BeOS controls and what else every app shows the same way.

pub mod agent_marks;
pub mod alert;
pub mod banner;
pub mod buttons;
pub mod charts;
pub mod color;
pub mod control;
pub mod dashboard;
pub mod find_bar;
pub mod image_view;
pub mod indicator;
pub mod key_hint;
pub mod light;
pub mod link_text;
pub mod list;
pub mod menu_field;
pub mod month;
pub mod picture_text;
pub mod ruler;
pub mod scroll;
pub mod segmented;
pub mod side_pane;
pub mod sidebar;
pub mod slider;
pub mod slim_scroll;
pub mod split;
pub mod status;
pub mod steps;
pub mod strip;
pub mod tabs;
pub mod text_control;
pub mod text_field;
pub mod text_view;
pub mod thumbs;
pub mod timeline;
pub mod toggle_matrix;
pub mod toolbar;
pub mod views;
pub mod wrap_table;

pub use alert::{
    ALERT_ICON, ALERT_TEXT_X, ALERT_WIDTH, Alert, AlertChain, AlertFrame, AppAlert, ChainPlaces, Conversation, ConversationField, Leaving, Timeout, Unsaved, WAYS_IN, alert_height, alert_title,
    alert_width, ask_to_save, button_row, message_width, open_access_alert, open_alert, open_alert_keeping, open_app_alert, open_app_alert_escaping, open_timed_alert, paragraph, paragraph_height,
    paragraph_lines,
    save_all::{FailureWords, Goes, Kind, Reason, Report, SaveAll, SaveAllAnswer, SaveAllEvent, SaveAllQuestion, StopCheck, UnsavedDoc, WordedSaveAll, ask_to_save_all, halt_save_all},
    ways_in,
};
pub use banner::{Banner, Tone, WARNING_AMBER, alert_card, alert_card_plain, banner_back, banner_height, countdown_box, countdown_box_about, verdict_mark};
pub use buttons::{
    ArrowButton, Button, CheckBox, DEFAULT_RING, GLYPH_BUTTON, Glyph, GlyphButton, LinkButton, MENU_MARK_ROOM, PaneSwitch, RadioButton, SMALL_BUTTON_HEIGHT, TEXT_BUTTON_PAD, TextButton, button_face,
    button_width, button_width_of, check_box_look, check_box_width, glyph_inset, link_button_width, lock_button, small_lock_button, text_button_width,
};
pub use charts::{CellGrid, Graph, GridCell, LegendItem, SPECTRUM_LABELS, Series, Spectrum, SpectrumSeries, legend, legend_height, nice_ceiling};
pub use color::{ColorControl, ColorWell, color_control_height};
pub use control::{Control, ControlState, DISABLED_OPACITY, control};
pub use find_bar::{find_bar, find_row, find_said};
pub use image_view::{ImageView, image_view};
pub use indicator::{INDICATOR_GAP, Indicator, indicators};
pub use key_hint::KeyHint;
pub use light::{LIGHT, Light, busy_of, light, light_of, paint as paint_light, paint_busy, paint_check, paint_turning, ring_of, turning_of};
pub use link_text::{LinkKind, LinkText, LinkTextEvent, Look as LinkLook, Words, WordsLink, link_text, words_rows};
pub use list::{Cell, Column, ColumnListView, HEADER_HEIGHT, ListModel, SortKey, list_height};
pub use menu_field::{ALL_CHOSEN, MenuField, NONE_CHOSEN, divider_for, line_up};
pub use month::MonthGrid;
pub use picture_text::TextLine;
pub use scroll::{SCROLL_BAR, ScrollBar, ScrollView};
pub use segmented::{Mark, Segment, SegmentedControl, segmented_width};
pub use side_pane::{Front, Panes, SidePane, side_divider, side_divider_within};
pub use sidebar::Sidebar;
pub use slider::Slider;
pub use slim_scroll::{SLIM_BAR, SLIM_NEAR, SlimScrollBar};
pub use split::{Split, split_divider, split_grip};
pub use status::{BASELINE_TO_BAR, STATUS_GAP, StatusBar, level_bar};
pub use steps::{STEPS_HEIGHT, StatusHeader, StepState, Steps, step_mark, step_row};
pub use strip::{STRIP_FADED, STRIP_HEIGHT, STRIP_ROW, STRIP_SIDE_HEAD, STRIP_SIDE_MAX, STRIP_SIDE_MIN, STRIP_SIDE_WIDTH, StripAction, StripGroup, StripTab, TabStrip};
pub use tabs::{TAB_HEIGHT, TabView, tabs_width};
pub use text_control::TextControl;
pub use text_field::{ByteLimitExceeded, FieldMessage, PasteAsked, TextField, TextFieldEvent, text_field};
pub use text_view::{TextView, text_view};
pub use thumbs::{Thumbnail, ThumbnailPicker};
pub use timeline::Timeline;
pub use toggle_matrix::{ToggleChange, ToggleHeading, ToggleMatrix, ToggleMatrixState};
pub use toolbar::{TOOL, ToolBar};
pub use views::{BBox, EmptyState, GROUP_HEADING, GroupHeading, Separator, StringView, Tag, caution_mark, error_mark, group_heading, heading, inline_error, inline_warning, separator, warning_mark};
pub use wrap_table::{ColumnWidth, SHARE_LEAST, WrapColumn, WrapTable};
