#![forbid(unsafe_code)]
//! `desktop` pure-Rust domain operations.

pub mod launcher;
pub mod role_window;
pub mod theme;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

pub const OPS: &[&str] = &[
    "desktop.theme_palettes",
    "desktop.i18n_tables",
    "desktop.ttk_style_spec",
    "desktop.pick_font_family",
    "desktop.center_geometry",
    "desktop.detect_lang",
    "desktop.load_strings",
    "desktop.translate_key",
    "desktop.reason_text",
    "desktop.join_error_text",
    "desktop.component_msg",
    "desktop.parse_dark_mode_probe",
    "desktop.classify_dpi_awareness",
    "desktop.format_dpi_log",
    "desktop.switch_spec",
    "desktop.card_label_style",
    "desktop.role_tables",
    "desktop.server_status",
    "desktop.cc_status",
    "desktop.link_status_text",
    "desktop.server_rows",
    "desktop.role_state_full",
    "desktop.parse_version",
    "desktop.compare_versions",
    "desktop.extract_github_release_tag",
    "desktop.build_server_command",
    "desktop.format_diag_report",
    "desktop.merge_cc_restore_state",
    "desktop.format_tray_text",
];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "theme_palettes" => theme::op_theme_palettes(payload),
        "i18n_tables" => theme::op_i18n_tables(payload),
        "ttk_style_spec" => theme::op_ttk_style_spec(payload),
        "pick_font_family" => theme::op_pick_font_family(payload),
        "center_geometry" => theme::op_center_geometry(payload),
        "detect_lang" => theme::op_detect_lang(payload),
        "load_strings" => theme::op_load_strings(payload),
        "translate_key" => theme::op_translate_key(payload),
        "reason_text" => theme::op_reason_text(payload),
        "join_error_text" => theme::op_join_error_text(payload),
        "component_msg" => theme::op_component_msg(payload),
        "parse_dark_mode_probe" => theme::op_parse_dark_mode_probe(payload),
        "classify_dpi_awareness" => theme::op_classify_dpi_awareness(payload),
        "format_dpi_log" => theme::op_format_dpi_log(payload),
        "switch_spec" => theme::op_switch_spec(payload),
        "card_label_style" => theme::op_card_label_style(payload),
        "role_tables" => role_window::op_role_tables(payload),
        "server_status" => role_window::op_server_status(payload),
        "cc_status" => role_window::op_cc_status(payload),
        "link_status_text" => role_window::op_link_status_text(payload),
        "server_rows" => role_window::op_server_rows(payload),
        "role_state_full" => role_window::op_role_state_full(payload),
        "parse_version" => launcher::op_parse_version(payload),
        "compare_versions" => launcher::op_compare_versions(payload),
        "extract_github_release_tag" => launcher::op_extract_github_release_tag(payload),
        "build_server_command" => launcher::op_build_server_command(payload),
        "format_diag_report" => launcher::op_format_diag_report(payload),
        "merge_cc_restore_state" => launcher::op_merge_cc_restore_state(payload),
        "format_tray_text" => launcher::op_format_tray_text(payload),
        _ => Err(RpcError::value_error(format!("unknown desktop op: {op}"))),
    }
}
