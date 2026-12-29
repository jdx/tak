//! Backfill history from published release binaries.
//!
//! A new adopter's first chart is empty, and an empty chart persuades nobody.
//! Rather than rebuilding a project at a hundred historical commits — hours of
//! compute, and impossible for anyone without a reproducible build — this
//! downloads the binaries the project already published and measures those.
//! Minutes, not hours, and it works for projects whose old commits no longer
//! build at all.
//!
//! Network and archive handling shell out to `curl` and `tar`/`unzip` for the
//! same reason [`crate::notes`] shells out to `git`: proxies, CA bundles and
//! credential helpers are already solved there, and the dependency tree stays
//! small.

use asset_picker::{AssetPicker, Format, detect_platform_from_url};
use jdx_err::{Context, OptionExt, Result, bail};
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    #[serde(rename = "tag_name")]
    pub tag: String,
    pub published_at: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    /// Drafts are visible to authenticated requests and are not published
    /// artefacts, so benchmarking one would record a version nobody can install.
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

/// GitHub's maximum, and the fewest round trips per page of history.
const PER_PAGE: usize = 100;
/// Bound the walk so a `--limit` larger than a project's history cannot spin.
const MAX_PAGES: usize = 10;

fn github_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .or_else(|_| std::env::var("GH_TOKEN"))
        .ok()
        .filter(|t| !t.is_empty())
}

/// Run curl, keeping the bearer token off the command line.
///
/// The split matters. A token passed as `-H` lands in argv, where any local
/// process reading `/proc` recovers it, so it goes over stdin via `--config -`.
/// The URL and output path are *not* secret and go as ordinary arguments —
/// which also sidesteps curl's config quoting, where a value containing `"` or
/// a newline would otherwise close the quoted field and inject further
/// directives. A crafted `browser_download_url` could then add its own `url =`
/// line and receive the Authorization header meant for GitHub.
fn curl(url: &str, output: Option<&Path>, auth: bool) -> Result<Vec<u8>> {
    // `proto`/`proto-redir` are the load-bearing part: `location` follows
    // redirects, and without pinning the redirect protocol a downgrade to
    // http:// on the same host would carry the Authorization header in clear.
    // Checking only the initial URL is not enough.
    let mut cfg = String::from(
        "silent\nshow-error\nlocation\nfail\nproto = \"=https\"\nproto-redir = \"=https\"\n",
    );
    cfg.push_str("header = \"User-Agent: tak\"\n");
    if auth && let Some(token) = github_token() {
        // curl's config format has no escape for `"` inside a quoted value, and
        // GitHub tokens are ASCII-alphanumeric with `_`, so a token containing
        // a quote is malformed rather than something to escape.
        if token.contains(['"', '\n', '\r']) {
            bail!("refusing to use a token containing quotes or newlines");
        }
        cfg.push_str(&format!("header = \"Authorization: Bearer {token}\"\n"));
    }

    // Only ever talk to https endpoints: a `http://` or `file://` redirect
    // target would send the header in clear or read local files.
    if !url.starts_with("https://") {
        bail!("refusing a non-https URL: {url}");
    }

    let mut cmd = Command::new("curl");
    cmd.arg("--config").arg("-");
    if let Some(p) = output {
        cmd.arg("-o").arg(p);
    }
    cmd.arg("--").arg(url);

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run curl — is it installed?")?;
    child
        .stdin
        .take()
        .context("curl stdin unavailable")?
        .write_all(cfg.as_bytes())?;

    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "curl failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// Releases for `repo` ("owner/name"), newest first, pre-releases excluded.
///
/// Pages until `limit` qualifying releases are found or the history runs out —
/// a first page consisting mostly of pre-releases would otherwise silently
/// return far fewer than asked for.
///
/// Uses the GitHub API directly rather than mise-versions: that index only
/// covers mise's curated registry, and backfill has to work for any project.
pub fn list_releases(repo: &str, limit: usize) -> Result<Vec<Release>> {
    let mut out: Vec<Release> = Vec::new();

    for page in 1..=MAX_PAGES {
        let url =
            format!("https://api.github.com/repos/{repo}/releases?per_page={PER_PAGE}&page={page}");
        let body = curl(&url, None, true)?;
        let batch: Vec<Release> =
            serde_json::from_slice(&body).context("could not parse the GitHub releases API")?;
        let exhausted = batch.len() < PER_PAGE;

        out.extend(
            batch
                .into_iter()
                .filter(|r| !r.prerelease && !r.draft && !r.assets.is_empty()),
        );

        if out.len() >= limit {
            break;
        }
        if exhausted {
            return Ok(finish(out, limit));
        }
        if page == MAX_PAGES {
            eprintln!(
                "warning: stopped after {MAX_PAGES} pages with {} of {limit} releases; \
                 older releases exist but were not fetched",
                out.len()
            );
        }
    }

    Ok(finish(out, limit))
}

fn finish(mut v: Vec<Release>, limit: usize) -> Vec<Release> {
    v.truncate(limit);
    v
}

/// Whether the picker's tables actually cover this host.
///
/// Kept in step with `asset_picker`'s own OS and arch tables; anything outside
/// them leaves its token list empty, which disables the corresponding filter
/// rather than rejecting.
fn host_is_recognised() -> bool {
    matches!(std::env::consts::OS, "linux" | "macos" | "windows")
        && matches!(std::env::consts::ARCH, "x86_64" | "aarch64")
}

/// The libc to select assets for.
///
/// Passing `None` makes the picker assume gnu on Linux, which is right for the
/// common case and wrong on Alpine, where a gnu binary simply will not start.
/// A musl-built `tak` is a good proxy for a musl host, and it is the only
/// signal available without shelling out.
///
/// This matters beyond whether the binary runs: musl and glibc builds have
/// different allocators and different startup costs, so picking the wrong one
/// measures something the project's users never execute.
fn host_libc() -> Option<String> {
    cfg!(target_env = "musl").then(|| "musl".to_string())
}

/// Can this asset actually serve as a benchmark subject?
///
/// The picker answers "which asset fits this platform", which is not the same
/// question. It will happily choose a source tarball when that is the only
/// candidate, or a `.7z` this code cannot unpack — and an unusable pick means a
/// skipped release rather than a fallback to the next-best asset. Filtering
/// first lets the picker choose the best of what remains.
fn is_usable_subject(name: &str) -> bool {
    let n = name.to_lowercase();

    // A .vsix is a zip, so `Format` classifies it as openable, but it is a VS
    // Code extension package — never a CLI binary. Admitting it wastes a
    // download and then skips the release with a confusing "no `tool` inside".
    if n.ends_with(".vsix") {
        return false;
    }

    // Checksums and signatures describe a release rather than being one. The
    // picker scores them positively — verified: given only
    // `tool-x86_64-unknown-linux-gnu.tar.gz.sha256` it returns exactly that —
    // because mise consumes sidecars deliberately elsewhere. Here they are
    // never a subject.
    const SIDECAR: [&str; 9] = [
        ".sha256",
        ".sha512",
        ".sha1",
        ".md5",
        ".asc",
        ".sig",
        ".pem",
        ".sbom",
        ".intoto.jsonl",
    ];
    if SIDECAR.iter().any(|e| n.ends_with(e)) {
        return false;
    }

    // Source drops contain no executable. Whole-word so `resource-cli` survives.
    let stem = n.rsplit('/').next().unwrap_or(&n);
    if ["source", "sources", "src"].iter().any(|t| {
        stem.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == *t)
    }) {
        return false;
    }

    // Only formats `fetch_binary` can actually open. Both sides ask `Format`
    // rather than matching suffixes independently, so a name like `.vsix` —
    // which is a zip — cannot pass the filter and then be rejected at unpack.
    match Format::from_file_name(&n) {
        // `Format::Raw` is a catch-all for "no recognised archive suffix",
        // which also covers `tool-linux-x86_64.json`, `.yaml`, `.run` and
        // anything else a project ships alongside its binaries. Those score on
        // their platform tokens, and marking one executable and running it
        // benchmarks the wrong program. A real bare binary has no extension at
        // all, or `.exe`.
        Format::Raw => {
            let base = n.rsplit('/').next().unwrap_or(&n);
            base.ends_with(".exe") || !has_file_extension(base)
        }
        // `tar` handles gz/xz/bz2/zst everywhere, but brotli and lz4 depend on
        // the host build. Admitting one only to fail at extraction turns a
        // usable release into a skipped one; excluding them lets the picker
        // choose a different asset instead.
        Format::Tar => !TAR_NEEDS_RARE_CODEC.iter().any(|e| n.ends_with(e)),
        Format::Zip => true,
        _ => false,
    }
}

/// Does this filename end in something that looks like a file extension?
///
/// "Contains a dot" is not the same question. A raw unix binary is routinely
/// published as `tool-v1.2.3-linux-x86_64`, and treating the version's dots as
/// an extension rejects a perfectly good subject. An extension is short, purely
/// alphanumeric, and not just digits — `json` and `yaml` qualify, the `3` at
/// the end of a version does not.
fn has_file_extension(base: &str) -> bool {
    match base.rsplit_once('.') {
        None => false,
        Some((_, ext)) => {
            !ext.is_empty()
                && ext.len() <= 6
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && !ext.chars().all(|c| c.is_ascii_digit())
        }
    }
}

/// Tar compressions that `tar` frequently cannot decompress unaided.
const TAR_NEEDS_RARE_CODEC: [&str; 4] = [".tar.br", ".tbr", ".tar.lz4", ".tlz4"];

pub fn pick_asset(assets: &[Asset]) -> Option<&Asset> {
    // The picker's platform tables cover the mainstream targets and skip the
    // OS or arch filter entirely when it does not recognise one — which on
    // FreeBSD or riscv64 would let a linux-x86_64 tarball match a machine that
    // cannot run it. Refusing to guess is the right answer for a tool whose
    // whole purpose is trustworthy numbers.
    if !host_is_recognised() {
        return None;
    }

    let usable: Vec<String> = assets
        .iter()
        .map(|a| a.name.clone())
        .filter(|n| is_usable_subject(n))
        .collect();

    // If any candidate states a platform, the ones that do not are not
    // trustworthy. Verified against the picker: a release shipping
    // `tool-x86_64-unknown-linux-gnu.tar.gz` alongside `tool.tar.gz` hands the
    // latter to a macOS host, because the linux asset is filtered out and the
    // unlabelled one has nothing to filter on. In a release that publishes
    // per-platform builds, an unlabelled archive is some other artefact — not a
    // universal binary — so measuring it is measuring the wrong thing.
    //
    // A genuinely universal release, where nothing declares a platform, is
    // untouched by this.
    let declares_platform = |n: &String| detect_platform_from_url(n).is_some();
    let names: Vec<String> = if usable.iter().any(declares_platform) {
        usable
            .into_iter()
            .filter(|n| declares_platform(n))
            .collect()
    } else {
        usable
    };
    let picked = AssetPicker::with_libc(
        std::env::consts::OS.to_string(),
        std::env::consts::ARCH.to_string(),
        host_libc(),
    )
    // A macOS `.app` bundle is not something we can invoke as a subject.
    .with_no_app(true)
    .pick_best_asset(&names)?;

    assets.iter().find(|a| a.name == picked)
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to run {what}"))?;
    if !out.status.success() {
        bail!(
            "{what} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Download `asset` into `dir`, unpack it, and return the path to `bin_name`.
///
/// Handles tarballs, zips and bare executables — the three shapes essentially
/// every CLI ships. The download is authenticated for the same reason the
/// listing is: a private repository's assets are not publicly readable, and
/// failing here after listing succeeded would skip every release.
pub fn fetch_binary(asset: &Asset, bin_name: &str, dir: &Path) -> Result<PathBuf> {
    // Start clean. Reusing a populated directory risks `find_binary` picking up
    // an executable left by an earlier release and attributing its measurement
    // to the wrong tag.
    std::fs::remove_dir_all(dir).ok();
    std::fs::create_dir_all(dir)?;
    // Asset names come from the API and are not trusted: `../../x` would escape
    // the per-release directory and write wherever it liked.
    let archive = dir.join(safe_component(&asset.name)?);

    curl(&asset.url, Some(&archive), true)?;

    // Same classifier the candidate filter used, so the two can never disagree.
    // Matching suffixes independently in each place is what let `.vsix` pass the
    // filter as a zip and then be rejected here as unknown.
    match Format::from_file_name(&asset.name) {
        // `tar -xf` sniffs the compression, so gz/xz/bz2/zst all work here.
        Format::Tar => run(
            Command::new("tar").args([
                "-xf",
                &archive.to_string_lossy(),
                "-C",
                &dir.to_string_lossy(),
            ]),
            "tar",
        )?,
        Format::Zip => run(
            Command::new("unzip").args([
                "-oq",
                &archive.to_string_lossy(),
                "-d",
                &dir.to_string_lossy(),
            ]),
            "unzip",
        )?,
        // The download is the artefact.
        Format::Raw => {
            make_executable(&archive)?;
            return Ok(archive);
        }
        // Unreachable via `pick_asset`, which filters these out, but a caller
        // could hand one over directly. Skipping loudly beats executing a
        // tarball as if it were a program, which is what the old suffix chain
        // did for anything it did not recognise.
        other => bail!("cannot unpack {} ({other:?})", asset.name),
    }

    let found = find_binary(dir, bin_name)
        .with_context(|| format!("no `{bin_name}` inside {}", asset.name))?;
    make_executable(&found)?;
    Ok(found)
}

/// Reduce an untrusted name to a single safe path component.
///
/// `Path::join` with a value containing `..` or separators escapes the intended
/// directory, and both asset names and tags come from the GitHub API.
fn safe_component(name: &str) -> Result<String> {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .with_context(|| format!("unusable name from the API: {name:?}"))?;
    Ok(base.to_string())
}

/// A filesystem-safe, collision-free directory name for a release.
///
/// Sanitising alone is not enough: tags may contain `/` (`release/1.0`), and
/// mapping both `v1/0` and `v1_0` to `v1_0` would let two releases share a
/// directory. The index keeps them distinct.
pub fn release_dir_name(index: usize, tag: &str) -> String {
    format!("{index:04}-{}", safe_dir_name(tag))
}

/// A filesystem-safe directory name for a release tag.
///
/// Tags may contain `/` (`release/1.0`) and are otherwise arbitrary, so anything
/// outside a conservative set becomes `_`.
fn safe_dir_name(tag: &str) -> String {
    let s: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = s.trim_matches('.');
    if trimmed.is_empty() {
        "release".to_string()
    } else {
        trimmed.to_string()
    }
}

fn make_executable(p: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(p)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(p, perms)?;
    }
    #[cfg(not(unix))]
    let _ = p;
    Ok(())
}

/// Names to accept for the executable.
///
/// Windows archives ship `tool.exe`, while `--bin` defaults to the repository
/// name without a suffix, so an exact-match-only search skips every Windows
/// release.
fn binary_candidates(name: &str) -> Vec<String> {
    let mut v = vec![name.to_string()];
    if cfg!(windows) && !name.ends_with(".exe") {
        v.push(format!("{name}.exe"));
    }
    v
}

/// Depth-limited search for the executable. Release archives nest one or two
/// levels at most; a full walk risks wandering into a vendored tree.
fn find_binary(dir: &Path, name: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, names: &[String], depth: u32) -> Option<PathBuf> {
        if depth > 3 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        let mut dirs = Vec::new();
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|f| names.iter().any(|n| n == f))
            {
                return Some(p);
            }
        }
        dirs.into_iter().find_map(|d| walk(&d, names, depth + 1))
    }
    walk(dir, &binary_candidates(name), 0)
}

/// Whether the current directory is inside a git work tree.
///
/// Distinguishes "not in a repository" from "tag not fetched", which otherwise
/// both surface as a missing tag and send people looking in the wrong place.
pub fn in_git_repo() -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Resolve a release tag to the commit it points at, if the tag is available
/// locally. Returns `None` rather than failing — a shallow clone legitimately
/// has no tags, and the caller can still report that precisely.
pub fn tag_commit(tag: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", &format!("{tag}^{{commit}}")])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Strip a leading `v` for display. Deliberately does no other normalisation —
/// tool version strings are frequently not semver and must stay opaque.
pub fn version_of(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// Lines of a failed build's output to show. Enough for a compiler's error
/// and the command that failed; the rest is progress noise.
const BUILD_TAIL: usize = 20;

/// Bytes read back from the end of a failed build's log to find its last
/// lines. A bound, so a build that printed gigabytes costs no more to report
/// than one that printed a page.
const BUILD_TAIL_BYTES: u64 = 64 * 1024;

/// Run `[build]`, anchored in a commit's checkout, and say how long it took.
///
/// Output goes to `log` rather than the terminal: twenty builds' worth of
/// compiler progress buries the lines saying what was recorded, and when a
/// build fails the error is at the end, which is what the failure shows. A
/// file rather than a pipe held in memory, because a verbose build across a
/// long backfill can print far more than tak should hold.
///
/// On Unix the build leads its own process group, registered with
/// [`crate::worktree::build_started`] so an interrupt can stop all of it.
///
/// The environment is tak's own plus `[build].env`, without `env_deny`
/// applied. That setting keeps a token from changing what a *measured*
/// command does; the build is not measured, and one fetching a private
/// dependency may need exactly the variable it removes.
pub fn run_build(build: &crate::config::Build, log: &Path) -> Result<std::time::Duration> {
    let started = std::time::Instant::now();
    let (program, args) = build.cmd.split_first().context("empty build command")?;
    let out = std::fs::File::create(log)
        .with_context(|| format!("could not create {}", log.display()))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .envs(&build.env)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    if let Some(dir) = &build.dir {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().with_context(|| match &build.dir {
        Some(d) if !d.is_dir() => format!("{} does not exist at this commit", d.display()),
        _ => format!("could not run {program}"),
    })?;
    #[cfg(unix)]
    crate::worktree::build_started(child.id());
    let status = child.wait();
    #[cfg(unix)]
    crate::worktree::build_finished();
    let status = status.context("could not wait for the build")?;
    if !status.success() {
        bail!("build failed ({status})\n{}", tail(log)?);
    }
    Ok(started.elapsed())
}

/// The last [`BUILD_TAIL`] lines of `log`, reading at most
/// [`BUILD_TAIL_BYTES`] from its end.
fn tail(log: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(log)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(BUILD_TAIL_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    // Starting mid-file almost always lands mid-line.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    Ok(lines[lines.len().saturating_sub(BUILD_TAIL)..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_asset_chooses_the_best_candidate() {
        let assets: Vec<Asset> = [
            "tool-x86_64-apple-darwin.tar.gz",
            "tool-x86_64-unknown-linux-gnu.tar.gz",
            "tool-x86_64-unknown-linux-musl.tar.gz",
            "tool-x86_64-unknown-linux-musl.tar.gz.sha256",
        ]
        .iter()
        .map(|n| Asset {
            name: n.to_string(),
            url: format!("https://example.invalid/{n}"),
        })
        .collect();

        // Only meaningful on the platform this asserts against.
        if std::env::consts::OS == "linux" && std::env::consts::ARCH == "x86_64" {
            let got = pick_asset(&assets).expect("something should match");
            // gnu, not musl, on a glibc host. The two builds differ in
            // allocator and startup cost, so the one users actually run is the
            // one worth measuring — and it is never the darwin asset or the
            // checksum file.
            let want = if cfg!(target_env = "musl") {
                "tool-x86_64-unknown-linux-musl.tar.gz"
            } else {
                "tool-x86_64-unknown-linux-gnu.tar.gz"
            };
            assert_eq!(got.name, want);
        }
    }

    #[test]
    fn version_strips_only_the_v_prefix() {
        assert_eq!(version_of("v1.2.3"), "1.2.3");
        assert_eq!(version_of("2024.01.15"), "2024.01.15");
        // Non-semver tags must survive untouched.
        assert_eq!(version_of("nightly"), "nightly");
        assert_eq!(version_of("lts-iron"), "lts-iron");
    }

    #[test]
    fn windows_archives_may_carry_an_exe_suffix() {
        let c = binary_candidates("mycli");
        assert!(c.iter().any(|i| i == "mycli"));
        if cfg!(windows) {
            assert!(c.iter().any(|i| i == "mycli.exe"));
        }
        // An explicit .exe must not become mycli.exe.exe.
        assert_eq!(binary_candidates("mycli.exe").len(), 1);
    }

    #[test]
    fn source_archives_are_not_benchmark_subjects() {
        // The picker selects these when they are the only candidate; they
        // contain no executable.
        assert!(!is_usable_subject("tool-1.0-source.tar.gz"));
        assert!(!is_usable_subject("tool-src.tar.gz"));
        assert!(!is_usable_subject("sources.zip"));
        // Whole-word, so a tool whose name merely contains "src" survives.
        assert!(is_usable_subject("resource-cli-linux-x86_64.tar.gz"));
        assert!(is_usable_subject("srcery-linux-amd64.tar.gz"));
    }

    #[test]
    fn sidecars_are_never_subjects() {
        // Verified against the real picker: given only the .sha256 it returns
        // exactly that, so the filter has to catch them.
        for n in [
            "tool-x86_64-unknown-linux-gnu.tar.gz.sha256",
            "tool-x86_64-unknown-linux-gnu.tar.gz.asc",
            "tool.sig",
            "tool.intoto.jsonl",
        ] {
            assert!(!is_usable_subject(n), "{n} should be rejected");
        }
    }

    /// A .vsix unpacks fine — it is a zip — but never contains a CLI binary,
    /// so admitting it costs a download and a confusing skip.
    #[test]
    fn vsix_is_openable_but_never_a_subject() {
        assert_eq!(Format::from_file_name("tool.vsix"), Format::Zip);
        assert!(!is_usable_subject("tool-linux-x86_64.vsix"));
    }

    /// `Format::Raw` means "no recognised archive suffix", which is not the
    /// same as "an executable".
    #[test]
    fn platform_tagged_metadata_is_not_a_subject() {
        for n in [
            "tool-linux-x86_64.json",
            "tool-linux-x86_64.yaml",
            "tool-linux-x86_64.run",
            "tool-linux-x86_64.txt",
        ] {
            assert!(!is_usable_subject(n), "{n} should be rejected");
        }
        // A genuine bare binary still qualifies.
        assert!(is_usable_subject("tool-linux-x86_64"));
        assert!(is_usable_subject("tool.exe"));
    }

    /// A version's dots are not a file extension, and rejecting on "contains a
    /// dot" threw away raw binaries that projects really do publish.
    #[test]
    fn a_versioned_bare_binary_is_still_a_subject() {
        assert!(is_usable_subject("tool-v1.2.3-linux-x86_64"));
        assert!(is_usable_subject("tool-1.2.3"));
        assert!(is_usable_subject("tool-linux-amd64-2024.01.15"));
    }

    #[test]
    fn extension_detection_distinguishes_versions_from_suffixes() {
        assert!(has_file_extension("tool.json"));
        assert!(has_file_extension("tool.yaml"));
        assert!(has_file_extension("tool.exe"));
        // Trailing version components, not extensions.
        assert!(!has_file_extension("tool-1.2.3"));
        assert!(!has_file_extension("tool-v1.2.3-linux-x86_64"));
        assert!(!has_file_extension("tool"));
    }

    #[test]
    fn tar_codecs_the_host_may_lack_are_skipped() {
        assert!(is_usable_subject("tool-linux-x86_64.tar.gz"));
        assert!(is_usable_subject("tool-linux-x86_64.tar.zst"));
        // Better to let the picker choose another asset than to fail at
        // extraction and skip the release entirely.
        assert!(!is_usable_subject("tool-linux-x86_64.tar.br"));
        assert!(!is_usable_subject("tool-linux-x86_64.tar.lz4"));
    }

    #[test]
    fn only_openable_formats_are_subjects() {
        assert!(is_usable_subject("tool-linux-x86_64.tar.gz"));
        assert!(is_usable_subject("tool-linux-x86_64.zip"));
        assert!(is_usable_subject("tool"));
        assert!(is_usable_subject("tool.exe"));
        // fetch_binary cannot open these, and picking one skips the release.
        assert!(!is_usable_subject("tool-linux-x86_64.7z"));
        assert!(!is_usable_subject("tool-linux-x86_64.gz"));
        assert!(!is_usable_subject("tool.rar"));
    }

    #[test]
    fn a_platform_asset_beats_a_source_drop() {
        let assets: Vec<Asset> = [
            "tool-1.0-source.tar.gz",
            "tool-x86_64-unknown-linux-gnu.tar.gz",
        ]
        .iter()
        .map(|n| Asset {
            name: n.to_string(),
            url: format!("https://example.invalid/{n}"),
        })
        .collect();
        if std::env::consts::OS == "linux" && std::env::consts::ARCH == "x86_64" {
            assert_eq!(
                pick_asset(&assets).map(|a| a.name.as_str()),
                Some("tool-x86_64-unknown-linux-gnu.tar.gz")
            );
        }
    }

    /// The picker disables a filter it cannot populate, so an unrecognised host
    /// must be refused before it ever gets there.
    #[test]
    fn unrecognised_hosts_are_refused() {
        let recognised = matches!(std::env::consts::OS, "linux" | "macos" | "windows")
            && matches!(std::env::consts::ARCH, "x86_64" | "aarch64");
        assert_eq!(host_is_recognised(), recognised);

        if !host_is_recognised() {
            let assets = vec![Asset {
                name: "tool-x86_64-unknown-linux-gnu.tar.gz".to_string(),
                url: "https://example.invalid/x".to_string(),
            }];
            assert!(pick_asset(&assets).is_none());
        }
    }

    /// The case that motivated the platform-evidence rule: a release with
    /// per-platform builds, none of them ours, plus an unlabelled archive.
    #[test]
    fn an_unlabelled_archive_never_substitutes_for_a_platform_build() {
        let assets: Vec<Asset> = ["tool-x86_64-unknown-linux-gnu.tar.gz", "tool.tar.gz"]
            .iter()
            .map(|n| Asset {
                name: n.to_string(),
                url: format!("https://example.invalid/{n}"),
            })
            .collect();

        // On linux/x86_64 the labelled asset is the right answer.
        if std::env::consts::OS == "linux" && std::env::consts::ARCH == "x86_64" {
            assert_eq!(
                pick_asset(&assets).map(|a| a.name.as_str()),
                Some("tool-x86_64-unknown-linux-gnu.tar.gz")
            );
        }
        // On macOS the linux asset does not apply, and falling back to
        // `tool.tar.gz` would benchmark whatever that happens to be.
        if std::env::consts::OS == "macos" {
            assert!(pick_asset(&assets).is_none());
        }
    }

    /// A release where nothing declares a platform is still usable — that is a
    /// real and common shape, and rejecting it would exclude those projects.
    #[test]
    fn a_wholly_unlabelled_release_is_still_usable() {
        let assets = vec![Asset {
            name: "tool.tar.gz".to_string(),
            url: "https://example.invalid/tool.tar.gz".to_string(),
        }];
        assert!(pick_asset(&assets).is_some());
    }

    #[test]
    fn a_release_of_only_source_yields_nothing() {
        let assets = vec![Asset {
            name: "tool-1.0-source.tar.gz".to_string(),
            url: "https://example.invalid/x".to_string(),
        }];
        assert!(pick_asset(&assets).is_none());
    }

    #[test]
    fn release_dirs_never_collide() {
        // Sanitising alone maps both of these to `v1_0`.
        assert_ne!(
            release_dir_name(0, "v1/0"),
            release_dir_name(1, "v1_0"),
            "distinct releases must not share a work directory"
        );
        assert_eq!(release_dir_name(7, "v1.2.3"), "0007-v1.2.3");
        // Path separators must not survive into the name.
        assert!(!release_dir_name(0, "release/1.0").contains('/'));
        // A tag of only punctuation still yields something usable.
        assert!(!release_dir_name(0, "...").is_empty());
    }

    /// A failed build shows its last lines, read from the end of the log,
    /// however much it printed before them.
    #[test]
    fn a_long_build_log_is_read_from_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("build.log");
        let mut text: String = (0..100_000).map(|i| format!("progress {i}\n")).collect();
        text.push_str("error: it broke\n");
        std::fs::write(&log, &text).unwrap();
        let got = tail(&log).unwrap();
        let lines: Vec<&str> = got.lines().collect();
        assert_eq!(lines.len(), BUILD_TAIL);
        assert_eq!(lines.last(), Some(&"error: it broke"));
        assert_eq!(lines[0], "progress 99981", "whole lines only");

        std::fs::write(&log, "one\ntwo\n").unwrap();
        assert_eq!(tail(&log).unwrap(), "one\ntwo");
    }

    #[test]
    fn finds_a_nested_binary() {
        let dir = std::env::temp_dir().join(format!("tak-find-{}", std::process::id()));
        let nested = dir.join("tool-1.0").join("bin");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("mycli"), b"#!/bin/sh\n").unwrap();

        assert_eq!(find_binary(&dir, "mycli"), Some(nested.join("mycli")));
        assert_eq!(find_binary(&dir, "absent"), None);

        std::fs::remove_dir_all(&dir).ok();
    }
}
