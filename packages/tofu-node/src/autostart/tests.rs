use super::*;
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn linux_desktop_entry_escapes_both_layers_and_rejects_newlines() {
    let entry = render_desktop_entry(&[r#"/opt/a$`"%\b/TofuRemote"#.into()], r"/work\dir").unwrap();
    assert!(entry.contains(r"\\$"), "{entry}");
    assert!(entry.contains(r"\\`"), "{entry}");
    assert!(entry.contains(r#"\\""#), "{entry}");
    assert!(entry.contains("%%"), "{entry}");
    assert!(entry.contains(r"\\\\b"), "{entry}");
    assert!(entry.contains(r"Path=/work\\dir"), "{entry}");
    assert!(entry.contains("Terminal=false\n"));
    assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));

    let err = render_desktop_entry(&["/opt/invalid\npath".into()], "/tmp").unwrap_err();
    assert_eq!(err.kind(), "value");
    assert!(err.message().contains("newline"));

    let cwd_err = render_desktop_entry(&["/opt/tofu".into()], "/bad\rcwd").unwrap_err();
    assert_eq!(cwd_err.kind(), "value");
    assert!(cwd_err.message().contains("newline"));
}

#[test]
fn linux_source_and_frozen_argv_render_cleanly() {
    let frozen = render_desktop_entry(&["/opt/Tofu space/TofuRemote".into()], "/opt").unwrap();
    assert!(frozen.contains("Exec=\"/opt/Tofu space/TofuRemote\"\n"));

    let source = render_desktop_entry(
        &[
            "/usr/bin/python3".into(),
            "-m".into(),
            "desktop.launcher".into(),
        ],
        "/repo",
    )
    .unwrap();
    assert!(source.contains("Exec=\"/usr/bin/python3\" \"-m\" \"desktop.launcher\"\n"));
}

#[test]
fn linux_entry_path_requires_absolute_xdg_config_home() {
    let home = Path::new("/home/tester");
    assert_eq!(
        linux_entry_path(home, None).unwrap(),
        PathBuf::from("/home/tester/.config/autostart/tofu-agent.desktop")
    );
    assert_eq!(
        linux_entry_path(home, Some("/tmp/cfg")).unwrap(),
        PathBuf::from("/tmp/cfg/autostart/tofu-agent.desktop")
    );
    let err = linux_entry_path(home, Some("relative")).unwrap_err();
    assert_eq!(err.kind(), "value");
    assert!(err.message().contains("absolute"));
}

#[test]
fn macos_launchagent_plist_renders_exact_argv_and_escapes_xml() {
    let plist = render_launchagent_plist(
        &[
            "/opt/Tofu & <Co>/Tofu".into(),
            "-m".into(),
            "desktop.launcher".into(),
        ],
        "/Users/alice/ToFu",
    )
    .unwrap();
    assert!(plist.contains("<key>Label</key>\n\t<string>com.tofu.agent</string>"));
    assert!(plist.contains("<string>/opt/Tofu &amp; &lt;Co&gt;/Tofu</string>"));
    assert!(plist.contains("<string>-m</string>"));
    assert!(plist.contains("<string>desktop.launcher</string>"));
    assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
    assert!(plist.contains("<key>WorkingDirectory</key>\n\t<string>/Users/alice/ToFu</string>"));
    assert_eq!(
        macos_entry_path(Path::new("/Users/alice")),
        PathBuf::from("/Users/alice/Library/LaunchAgents/com.tofu.agent.plist")
    );
}

#[test]
fn windows_cmdline_matches_python_list2cmdline() {
    assert_eq!(
        windows_cmdline(&[r"C:\Program Files\Tofu\TofuRemote.exe".into()]),
        r#""C:\Program Files\Tofu\TofuRemote.exe""#
    );
    assert_eq!(
        windows_cmdline(&[
            r"C:\Program Files\Python\python.exe".into(),
            "-m".into(),
            "desktop.launcher".into(),
        ]),
        r#""C:\Program Files\Python\python.exe" -m desktop.launcher"#
    );
    assert_eq!(
        windows_cmdline(&[r"C:\dir with space\".into()]),
        r#""C:\dir with space\\""#
    );
    assert_eq!(windows_cmdline(&[r#"a"b"#.into()]), r#"a\"b"#);
    assert_eq!(windows_cmdline(&["".into()]), r#""""#);
}

#[test]
fn file_entry_publish_reinstall_disable_and_refuse_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("autostart").join("tofu-agent.desktop");
    let body = render_desktop_entry(&["/opt/Tofu space/TofuRemote".into()], "/opt").unwrap();

    apply_file_entry(&target, true, Some(body.as_bytes())).unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    apply_file_entry(&target, true, Some(body.as_bytes())).unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), body);

    apply_file_entry(&target, false, None).unwrap();
    apply_file_entry(&target, false, None).unwrap();
    assert!(!target.exists());

    #[cfg(unix)]
    {
        let other = dir.path().join("unrelated");
        fs::write(&other, "keep").unwrap();
        std::os::unix::fs::symlink(&other, &target).unwrap();
        let err_enable = apply_file_entry(&target, true, Some(body.as_bytes())).unwrap_err();
        assert_eq!(err_enable.kind(), "value");
        assert!(err_enable.message().contains("symlink"));
        let err_disable = apply_file_entry(&target, false, None).unwrap_err();
        assert_eq!(err_disable.kind(), "value");
        assert!(err_disable.message().contains("symlink"));
        assert_eq!(fs::read_to_string(&other).unwrap(), "keep");
    }
}

#[test]
fn linux_systemd_unit_and_file_backends_operate_strictly_inside_temp_home() {
    let fake_home = tempfile::tempdir().unwrap();
    let argv = vec![
        "/opt/Tofu App/tofu".to_owned(),
        "desktop".to_owned(),
        "--no-browser".to_owned(),
    ];

    let desktop = FileAutostartBackend::linux_desktop(fake_home.path().to_path_buf(), None);
    assert_eq!(desktop.kind(), AutostartKind::LinuxDesktop);
    assert!(!desktop.status().unwrap().enabled);
    let enabled = desktop.enable(&argv, "/work/dir").unwrap();
    assert!(enabled.enabled);
    assert!(desktop.entry_path().unwrap().is_file());
    assert!(desktop.status().unwrap().enabled);
    let disabled = desktop.disable().unwrap();
    assert!(!disabled.enabled);
    assert!(!desktop.entry_path().unwrap().exists());

    let systemd = FileAutostartBackend::linux_systemd(fake_home.path().to_path_buf(), None);
    assert_eq!(systemd.kind(), AutostartKind::LinuxSystemdUser);
    assert!(!systemd.status().unwrap().enabled);
    let st = systemd.enable(&argv, "/work/dir").unwrap();
    assert!(st.enabled);
    let unit_path = systemd.entry_path().unwrap();
    let unit_text = fs::read_to_string(&unit_path).unwrap();
    assert!(unit_text.contains("[Unit]\nDescription=Tofu Desktop Companion\n"));
    assert!(unit_text.contains("ExecStart=\"/opt/Tofu App/tofu\" \"desktop\" \"--no-browser\"\n"));
    assert!(unit_text.contains("WorkingDirectory=\"/work/dir\"\n"));
    assert!(unit_text.contains("WantedBy=default.target\n"));
    #[cfg(unix)]
    {
        let wants_link = unit_path
            .parent()
            .unwrap()
            .join("default.target.wants")
            .join(SYSTEMD_UNIT_NAME);
        assert!(
            fs::symlink_metadata(&wants_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "enable must create default.target.wants symlink"
        );
        assert_eq!(
            fs::read_link(&wants_link).unwrap(),
            PathBuf::from(format!("../{SYSTEMD_UNIT_NAME}"))
        );
        assert!(systemd.status().unwrap().enabled);
        assert!(systemd.enable(&argv, "/work/dir").unwrap().enabled);
    }
    assert!(!systemd.disable().unwrap().enabled);
    #[cfg(unix)]
    {
        let wants_link = unit_path
            .parent()
            .unwrap()
            .join("default.target.wants")
            .join(SYSTEMD_UNIT_NAME);
        assert!(fs::symlink_metadata(&wants_link).is_err());
        assert!(!systemd.status().unwrap().enabled);
    }

    let macos = FileAutostartBackend::macos_launchagent(fake_home.path().to_path_buf());
    assert_eq!(macos.kind(), AutostartKind::MacosLaunchAgent);
    assert!(!macos.status().unwrap().enabled);
    let mac_st = macos.enable(&argv, "/Users/demo").unwrap();
    assert!(mac_st.enabled);
    assert_eq!(mac_st.platform, "macos");
    let plist = fs::read_to_string(macos.entry_path().unwrap()).unwrap();
    assert!(plist.contains("<string>/opt/Tofu App/tofu</string>"));
    assert!(!macos.disable().unwrap().enabled);
}

#[test]
fn windows_registry_backend_round_trips_with_in_memory_store() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemRegistry(Mutex<HashMap<(String, String), String>>);

    impl WindowsRegistryStore for MemRegistry {
        fn get_string(&self, key: &str, value: &str) -> Result<Option<String>, AutostartError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(&(key.to_owned(), value.to_owned()))
                .cloned())
        }
        fn set_string(&self, key: &str, value: &str, data: &str) -> Result<(), AutostartError> {
            self.0
                .lock()
                .unwrap()
                .insert((key.to_owned(), value.to_owned()), data.to_owned());
            Ok(())
        }
        fn delete_value(&self, key: &str, value: &str) -> Result<(), AutostartError> {
            self.0
                .lock()
                .unwrap()
                .remove(&(key.to_owned(), value.to_owned()));
            Ok(())
        }
    }

    let backend = WindowsRegistryAutostartBackend::new(MemRegistry::default());
    assert_eq!(backend.kind(), AutostartKind::WindowsRegistry);
    assert!(!backend.status().unwrap().enabled);

    let st = backend
        .enable(
            &[
                r"C:\Program Files\Tofu\tofu.exe".into(),
                "desktop".into(),
                "--no-browser".into(),
            ],
            r"C:\Program Files\Tofu",
        )
        .unwrap();
    assert!(st.enabled);
    assert_eq!(st.platform, "windows");
    assert_eq!(
        backend
            .store()
            .get_string(RUN_KEY, RUN_VALUE)
            .unwrap()
            .as_deref(),
        Some(r#""C:\Program Files\Tofu\tofu.exe" desktop --no-browser"#)
    );
    assert!(backend.status().unwrap().enabled);

    assert!(!backend.disable().unwrap().enabled);
    assert!(!backend.status().unwrap().enabled);

    let err = backend.enable(&[], "").unwrap_err();
    assert_eq!(err.kind(), "value");
}
