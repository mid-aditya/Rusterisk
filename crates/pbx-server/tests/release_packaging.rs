use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

#[test]
fn docker_and_release_files_define_locked_cross_platform_builds() {
    let root = workspace_root();

    let dockerfile = fs::read_to_string(root.join("Dockerfile")).expect("Dockerfile");
    assert!(dockerfile.contains("COPY Cargo.toml Cargo.lock"));
    assert!(dockerfile.contains("cargo build --release --locked -p pbx-server"));
    assert!(dockerfile.contains("COPY config.toml.example"));
    assert!(dockerfile.contains("USER rusterisk"));
    assert!(dockerfile.contains("STOPSIGNAL SIGINT"));

    let ignore = fs::read_to_string(root.join(".dockerignore")).expect(".dockerignore");
    assert!(ignore.contains("target/"));
    assert!(
        !ignore.lines().any(|line| line.trim() == "Cargo.lock"),
        "Cargo.lock must stay in the Docker build context"
    );

    let release =
        fs::read_to_string(root.join(".github/workflows/release.yml")).expect("release workflow");
    for needle in [
        "v*",
        "ubuntu-latest",
        "windows-latest",
        "cargo build --release --locked -p pbx-server",
        "scripts/package-release.sh",
        "scripts/package-release.ps1",
        "actions/upload-artifact@v4",
        "softprops/action-gh-release@v2",
        "docker/build-push-action@v6",
        "ghcr.io/${{ github.repository }}",
    ] {
        assert!(
            release.contains(needle),
            "release workflow missing `{needle}`"
        );
    }
}

#[test]
fn packaging_script_creates_archive_and_sha256_checksum() {
    let root = workspace_root();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let temp = std::env::temp_dir().join(format!(
        "rusterisk-release-test-{}-{nanos}",
        std::process::id()
    ));
    let out = temp.join("out");
    fs::create_dir_all(&out).expect("temp out dir");
    let dummy = temp.join(if cfg!(windows) { "dummy.exe" } else { "dummy" });
    fs::write(&dummy, b"stub-binary").expect("dummy binary");

    #[cfg(windows)]
    {
        let script = root.join("scripts").join("package-release.ps1");
        let status = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .args(["-Version", "9.9.9", "-BinaryPath"])
            .arg(&dummy)
            .arg("-OutDir")
            .arg(&out)
            .status()
            .expect("run package-release.ps1");
        assert!(status.success(), "package-release.ps1 failed");
    }

    #[cfg(not(windows))]
    {
        let script = root.join("scripts").join("package-release.sh");
        let status = Command::new("bash")
            .arg(&script)
            .args(["9.9.9"])
            .arg(&dummy)
            .arg(&out)
            .status()
            .expect("run package-release.sh");
        assert!(status.success(), "package-release.sh failed");
    }

    let mut archive: Option<PathBuf> = None;
    let mut checksum: Option<PathBuf> = None;
    for entry in fs::read_dir(&out).expect("out dir entries") {
        let path = entry.expect("entry").path();
        let name = path
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .to_string();
        if name.ends_with(".sha256") {
            checksum = Some(path);
        } else if name.starts_with("rusterisk-9.9.9-") {
            archive = Some(path);
        }
    }
    let archive = archive.expect("archive created");
    let checksum = checksum.expect("checksum file created");
    let archive_name = archive.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        archive_name.ends_with(".zip") || archive_name.ends_with(".tar.gz"),
        "unexpected archive name: {archive_name}"
    );
    assert!(fs::metadata(&archive).expect("archive metadata").len() > 100);

    let checksum_text = fs::read_to_string(&checksum).expect("checksum text");
    let line = checksum_text.lines().next().expect("checksum line");
    let hash = line.split_whitespace().next().expect("hash token");
    assert_eq!(hash.len(), 64, "sha256 hex length");
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(line.contains(&archive_name));

    let _ = fs::remove_dir_all(&temp);
}
