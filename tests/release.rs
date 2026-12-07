//! Tests for the release gate and release archive contract.

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    struct TestDir(tempfile::TempDir);

    impl TestDir {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("create test directory"))
        }

        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn run_script(name: &str, args: &[&str]) -> Output {
        let root = repo_root();
        Command::new(root.join("scripts").join(name))
            .args(args)
            .current_dir(root)
            .output()
            .unwrap_or_else(|error| panic!("failed to run {name}: {error}"))
    }

    fn assert_success(output: &Output) {
        assert!(
            output.status.success(),
            "command failed: {}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn checksum_check(directory: &Path, manifest: &str) -> Output {
        let output = Command::new("sha256sum").args(["--version"]).output();
        if output.is_ok_and(|result| result.status.success()) {
            Command::new("sha256sum")
                .args(["-c", manifest])
                .current_dir(directory)
                .output()
                .expect("run sha256sum")
        } else {
            Command::new("shasum")
                .args(["-a", "256", "-c", manifest])
                .current_dir(directory)
                .output()
                .expect("run shasum")
        }
    }

    /// Extract inline Markdown link targets, ignoring fenced code blocks.
    fn markdown_link_targets(markdown: &str) -> Vec<String> {
        let mut targets = Vec::new();
        let mut in_fence = false;
        for line in markdown.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            let mut rest = line;
            while let Some(start) = rest.find("](") {
                let after = &rest[start + 2..];
                let mut depth = 0usize;
                let mut end = None;
                for (index, character) in after.char_indices() {
                    match character {
                        '(' => depth += 1,
                        ')' if depth == 0 => {
                            end = Some(index);
                            break;
                        }
                        ')' => depth -= 1,
                        _ => {}
                    }
                }
                let Some(end) = end else { break };
                targets.push(after[..end].trim().to_string());
                rest = &after[end + 1..];
            }
        }
        targets
    }

    /// Whether a Markdown target is an absolute URL (`https:`, `mailto:`, ...)
    /// rather than a path relative to the containing document.
    fn has_url_scheme(target: &str) -> bool {
        let Some(colon) = target.find(':') else {
            return false;
        };
        let mut scheme = target[..colon].chars();
        scheme.next().is_some_and(|c| c.is_ascii_alphabetic())
            && scheme.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    }

    /// Every relative link in `markdown` must resolve inside the extracted
    /// release. Anchors and absolute URLs are skipped because they do not name
    /// an archive member.
    fn assert_markdown_links_resolve(root: &Path, markdown: &Path) {
        let content = fs::read_to_string(markdown)
            .unwrap_or_else(|error| panic!("read {}: {error}", markdown.display()));
        let relative = markdown.strip_prefix(root).unwrap_or(markdown);
        for target in markdown_link_targets(&content) {
            if target.is_empty()
                || target.starts_with('#')
                || target.starts_with("//")
                || has_url_scheme(&target)
            {
                continue;
            }
            let path = target
                .split(['#', '?'])
                .next()
                .expect("split always yields at least one element");
            if path.is_empty() {
                continue;
            }
            let resolved = markdown.parent().unwrap_or(root).join(path);
            assert!(
                resolved.exists(),
                "packaged relative link from {} to {target} is missing at {}",
                relative.display(),
                resolved.display()
            );
        }
    }

    fn collect_markdown_files(directory: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
        {
            let path = entry.expect("read directory entry").path();
            if path.is_dir() {
                collect_markdown_files(&path, files);
            } else if matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("md")
            ) {
                files.push(path);
            }
        }
    }

    #[test]
    fn release_tag_must_match_cargo_metadata() {
        let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
        let output = run_script("validate-release-tag.sh", &[&tag]);
        assert_success(&output);
        assert!(String::from_utf8_lossy(&output.stdout).contains("matches Cargo package version"));

        for invalid in ["v", "release", "v1.2", "v1.2.3-rc1", "v../1.2.3"] {
            let output = run_script("validate-release-tag.sh", &[invalid]);
            assert!(!output.status.success(), "{invalid} should be rejected");
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("release tag must have the form vX.Y.Z"));
        }

        let mismatch = if env!("CARGO_PKG_VERSION") == "0.0.0" {
            "v0.0.1"
        } else {
            "v0.0.0"
        };
        let output = run_script("validate-release-tag.sh", &[mismatch]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("does not match Cargo package version"));
    }

    #[test]
    fn release_package_rejects_non_semver_tags_before_creating_paths() {
        let temp = TestDir::new();
        let output_dir = temp.path().join("dist");
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_fl"));
        let output = run_script(
            "package-release.sh",
            &[
                "v../1.2.3",
                binary.to_str().expect("binary path should be UTF-8"),
                output_dir.to_str().expect("output path should be UTF-8"),
            ],
        );
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("release package tag must have the form vX.Y.Z"));
        assert!(
            !output_dir.exists(),
            "invalid tag must not create output paths"
        );
    }

    #[test]
    fn release_archive_contains_executable_docs_license_and_checksums() {
        let temp = TestDir::new();
        let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
        let output_dir = temp.path().join("dist");
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_fl"));
        let output = run_script(
            "package-release.sh",
            &[
                &tag,
                binary.to_str().expect("binary path should be UTF-8"),
                output_dir.to_str().expect("output path should be UTF-8"),
            ],
        );
        assert_success(&output);

        let version = env!("CARGO_PKG_VERSION");
        let package_name = format!("flare-{version}-linux-x86_64");
        let archive = output_dir.join(format!("{package_name}.tar.gz"));
        let archive_checksum = output_dir.join(format!("{package_name}.tar.gz.sha256"));
        assert!(archive.is_file(), "release archive was not created");
        assert!(
            archive_checksum.is_file(),
            "archive checksum was not created"
        );

        let listing = Command::new("tar")
            .args([
                "-tvzf",
                archive.to_str().expect("archive path should be UTF-8"),
            ])
            .output()
            .expect("list release archive");
        assert_success(&listing);
        let listing = String::from_utf8_lossy(&listing.stdout);
        for required in [
            "README.md",
            "LICENSE",
            "rust-toolchain.toml",
            "docs/spec.md",
            "docs/firebase-security.md",
            "docs/release-checklist.md",
            "examples/scripts/01_basic.fl",
            "SHA256SUMS",
        ] {
            assert!(
                listing.contains(&format!("{package_name}/{required}")),
                "release archive is missing {required}: {listing}"
            );
        }
        let executable_line = listing
            .lines()
            .find(|line| line.ends_with("/fl"))
            .expect("release archive should contain fl");
        assert!(
            executable_line.starts_with("-rwxr-xr-x"),
            "fl should be executable in the archive: {executable_line}"
        );

        let extracted = temp.path().join("extracted");
        fs::create_dir(&extracted).expect("create extraction directory");
        let extraction = Command::new("tar")
            .args([
                "-xzf",
                archive.to_str().expect("archive path should be UTF-8"),
                "-C",
                extracted.to_str().expect("extracted path should be UTF-8"),
            ])
            .output()
            .expect("extract release archive");
        assert_success(&extraction);

        let package_dir = extracted.join(&package_name);
        for required in [
            "fl",
            "README.md",
            "LICENSE",
            "rust-toolchain.toml",
            "docs/spec.md",
            "docs/firebase-security.md",
            "docs/release-checklist.md",
            "examples/scripts/01_basic.fl",
            "SHA256SUMS",
        ] {
            assert!(
                package_dir.join(required).is_file(),
                "extracted release is missing {required}"
            );
        }
        let mode = fs::metadata(package_dir.join("fl"))
            .expect("read extracted executable metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode & 0o111, 0o111, "extracted fl is not executable");

        assert_success(&checksum_check(&package_dir, "SHA256SUMS"));
        assert_success(&checksum_check(
            &output_dir,
            archive_checksum
                .file_name()
                .and_then(|name| name.to_str())
                .expect("checksum path should be UTF-8"),
        ));

        let mut markdown_files = Vec::new();
        collect_markdown_files(&package_dir, &mut markdown_files);
        assert!(
            !markdown_files.is_empty(),
            "extracted release should contain Markdown documentation"
        );
        for markdown in &markdown_files {
            assert_markdown_links_resolve(&package_dir, markdown);
        }

        let sums = fs::read_to_string(package_dir.join("SHA256SUMS")).expect("read SHA256SUMS");
        for required in [
            "rust-toolchain.toml",
            "docs/firebase-security.md",
            "docs/release-checklist.md",
            "examples/scripts/01_basic.fl",
        ] {
            assert!(
                sums.lines().any(|line| line.ends_with(required)),
                "SHA256SUMS is missing {required}: {sums}"
            );
        }
    }

    #[test]
    fn release_archive_supports_custom_platform_naming() {
        let temp = TestDir::new();
        let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
        let output_dir = temp.path().join("dist");
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_fl"));
        let platform = "aarch64-apple-darwin";
        let output = run_script(
            "package-release.sh",
            &[
                &tag,
                binary.to_str().expect("binary path should be UTF-8"),
                output_dir.to_str().expect("output path should be UTF-8"),
                platform,
            ],
        );
        assert_success(&output);

        let version = env!("CARGO_PKG_VERSION");
        let package_name = format!("flare-{version}-{platform}");
        let archive = output_dir.join(format!("{package_name}.tar.gz"));
        let archive_checksum = output_dir.join(format!("{package_name}.tar.gz.sha256"));
        assert!(archive.is_file(), "custom platform archive was not created");
        assert!(
            archive_checksum.is_file(),
            "custom platform checksum was not created"
        );
    }
}
