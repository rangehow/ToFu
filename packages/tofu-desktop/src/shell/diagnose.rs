//! Bilingual desktop startup failure diagnosis.

use tofu_desktop_shell::DesktopLang;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupDiagnosis {
    pub title: String,
    pub explanation: String,
    pub hint: String,
    pub is_port_conflict: bool,
}

pub fn is_port_conflict_message(summary: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    (lower.contains("port ")
        && (lower.contains("owned by")
            || lower.contains("already in use")
            || lower.contains("occupied")
            || lower.contains("busy")
            || lower.contains("conflict")))
        || lower.contains("address already in use")
        || lower.contains("eaddrinuse")
}

pub fn diagnose_startup_error(summary: &str, lang: DesktopLang) -> StartupDiagnosis {
    let lower = summary.to_ascii_lowercase();
    if is_port_conflict_message(summary) {
        return StartupDiagnosis {
            title: if lang.is_zh() {
                "指定端口已被占用".into()
            } else {
                "Selected port is already in use".into()
            },
            explanation: if lang.is_zh() {
                "另一个本地程序正在使用您指定的端口。可以直接让 Tofu 自动切换到空闲端口启动。"
                    .into()
            } else {
                "Another local process is listening on the requested port. Tofu can automatically pick an open loopback port for you.".into()
            },
            hint: if lang.is_zh() {
                "点击下方「自动切换空闲端口启动」即可立即恢复，无需手动查杀进程。".into()
            } else {
                "Click “Auto-Switch Free Port” below to launch immediately without stopping other apps.".into()
            },
            is_port_conflict: true,
        };
    }
    if lower.contains("permission denied") || lower.contains("read-only") {
        return StartupDiagnosis {
            title: if lang.is_zh() {
                "目录权限不足".into()
            } else {
                "Directory permission denied".into()
            },
            explanation: if lang.is_zh() {
                "Tofu 无法在当前安装目录或数据目录中写入运行时文件。".into()
            } else {
                "Tofu could not write runtime files inside its install or data directory.".into()
            },
            hint: if lang.is_zh() {
                "请确认安装目录可写，或将便携版解压至用户目录后重试。".into()
            } else {
                "Ensure the install or user data folder is writable, or extract portable builds into your user directory.".into()
            },
            is_port_conflict: false,
        };
    }
    if lower.contains("storage") || lower.contains("tofudb") || lower.contains("lock") {
        return StartupDiagnosis {
            title: if lang.is_zh() {
                "本地存储初始化受阻".into()
            } else {
                "Local storage could not initialize".into()
            },
            explanation: if lang.is_zh() {
                "另一个进程可能正在使用同一数据目录，或磁盘空间不足。".into()
            } else {
                "Another process may still hold the data directory lock, or disk space may be low."
                    .into()
            },
            hint: if lang.is_zh() {
                "请稍候几秒点击重试，或查看下方日志定位占用进程。".into()
            } else {
                "Wait a few seconds and click Retry, or expand Technical Details below.".into()
            },
            is_port_conflict: false,
        };
    }
    StartupDiagnosis {
        title: if lang.is_zh() {
            "Tofu 启动未能完成".into()
        } else {
            "Tofu could not finish starting".into()
        },
        explanation: if lang.is_zh() {
            "本地服务在启动过程中遇到了意外错误。你可以直接重试，或复制诊断信息以便排查。".into()
        } else {
            "The local service ran into an unexpected error during startup. You can retry directly or copy the diagnostic report.".into()
        },
        hint: if lang.is_zh() {
            "详细错误与日志路径已汇总在下方诊断面板中。".into()
        } else {
            "Full details and log file paths are included in Technical Details below.".into()
        },
        is_port_conflict: false,
    }
}
