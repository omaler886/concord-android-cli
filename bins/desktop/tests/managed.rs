use std::process::Command;

#[test]
fn manager_rejects_unusable_android_profiles_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("startup-config");
    let original = dir.path().join("config.yaml");
    std::fs::write(&original, "untouched").unwrap();
    for (profile, valid) in [
        ("mixed-port: 29871\ntun: {enable: false}", true),
        ("mixed-port: 80", false),
        ("tun: {enable: true}", false),
        ("mixed-port: [", false),
        ("", false),
    ] {
        std::fs::write(&file, profile).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_concord"))
            .args(["-t", "-d"])
            .arg(dir.path())
            .arg("-f")
            .arg(&file)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), valid, "{profile}: {output:?}");
        if !valid {
            let start = Command::new(env!("CARGO_BIN_EXE_concord"))
                .arg("-d")
                .arg(dir.path())
                .arg("-f")
                .arg(&file)
                .output()
                .unwrap();
            assert_eq!(start.status.code(), Some(1), "{profile}: {start:?}");
        }
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "untouched");
    }
}
