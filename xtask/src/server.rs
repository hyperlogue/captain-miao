//! Turns a `miao-server` binary into a packed payload — the thing a
//! dashboard carries and deploys to a remote host that hasn't got a server
//! (`docs/crate-split.md`).
//!
//! **Obtaining a server and building the dashboard are separate concerns**, and
//! this module keeps them that way. Three sources produce the same [`Payload`]:
//! [`build`] cross-compiles one from this workspace, [`from_file`] takes one
//! somebody already has, and [`fetch`] downloads one from a published release.
//! Everything downstream is written once against the result and never learns
//! which it was — including the dashboard's own build, which is handed the
//! finished archives through a manifest and `include_bytes!`es them.
//!
//! Where a payload came from still has to be *recorded*, because the workspace
//! version is the only thing a released artifact is keyed on and it does not move
//! between dev builds — so a version match cannot tell one `0.2.1` server from
//! another. [`Provenance`] names the source for the human, and the sha256 every
//! payload carries is what tells the builds apart on the wire.
//!
//! Cargo is left in charge of *whether* a rebuild is needed: [`build`] always
//! invokes it, and cargo does nothing when nothing changed. Only the packing
//! step is memoised here, keyed on the digest of the binary that arrived,
//! because compressing ~9 MB at maximum effort is the one part that would
//! otherwise cost real time on a no-op run.
//!
//! **The fallible functions here return `Result<_, String>` rather than
//! `anyhow::Result`.** `xtask` is a build tool whose caller's whole handling of
//! a failure is to print it and set an exit code: there is no layer above that
//! adds context, inspects a source chain, or downcasts. A `String` says that
//! outright, and it keeps every message something written for the person running
//! `cargo xtask dist` — which is the only reader an error here ever gets.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use liblzma::write::XzEncoder;
use sha2::{Digest, Sha256};

// =============================================================================
// Names, and where a release lives
// =============================================================================

/// The cargo package we build. Distinct from [`SERVER_BIN`] since the rename:
/// `cargo -p` still wants the package name, everything downstream wants the file.
const SERVER_PKG: &str = "captain-miao-server";

/// The binary that package produces — the artifact filename, the tar member, and
/// the release asset stem. Anything naming the *file* uses this, not the package.
const SERVER_BIN: &str = "miao-server";

/// The glibc floor `cargo-zigbuild` links `*-linux-gnu` targets against.
///
/// 2.28 is Debian 10 / RHEL 8 / Ubuntu 18.10, which covers every server distro
/// still receiving updates, and it is deliberately *lower* than the dashboard's
/// own floor (2.35, from release CI's ubuntu-22.04 runners): the dashboard runs
/// on a laptop you keep current, the server runs on whatever the fleet is.
/// Picking glibc over musl is the ruling in `docs/crate-split.md` — musl's static
/// NSS drops LDAP/SSSD and its utmp is stubbed, both of which mainstream server
/// fleets actually use.
pub const GLIBC_FLOOR: &str = "2.28";

/// Where [`fetch`] looks for a published server, minus the tag and filename.
///
/// Overridable so a fork, a private mirror, or a test can be pointed somewhere
/// else without a code change — the URL shape is the contract, not the host.
pub const RELEASE_BASE: &str = "https://github.com/hyperlogue/captain-miao/releases/download";

// =============================================================================
// Provenance
// =============================================================================

/// Where a payload came from. Recorded rather than inferred: the three sources
/// are indistinguishable by the time the bytes are packed, and "which server is
/// this" is the question a bundled dashboard exists to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provenance {
    /// Cross-compiled from this workspace by [`build`].
    Built(Strategy),
    /// A binary the caller already had, taken as-is by [`from_file`].
    Local,
    /// Downloaded from a published release by [`fetch`].
    Fetched { version: String },
}

impl Provenance {
    pub fn label(&self) -> String {
        match self {
            Provenance::Built(s) => s.label().to_string(),
            Provenance::Local => "local file".to_string(),
            Provenance::Fetched { version } => format!("release v{version}"),
        }
    }

    /// The build strategy, when we were the ones who built it. `None` for a
    /// binary that arrived from elsewhere — we know nothing about how it was
    /// linked, and guessing is what [`unpinned_floor`] must not do.
    pub fn strategy(&self) -> Option<Strategy> {
        match self {
            Provenance::Built(s) => Some(*s),
            _ => None,
        }
    }
}

// =============================================================================
// Choosing a build strategy
// =============================================================================

/// How a given target gets built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// Plain `cargo build` — the target is this machine's own.
    Native,
    /// `cargo zigbuild`, which brings its own C cross-compiler and target libc.
    /// The only strategy that handles the server's bundled-SQLite amalgamation
    /// without a distro cross toolchain installed.
    Zigbuild,
    /// `cross`, which runs the build in a per-target container.
    Cross,
}

impl Strategy {
    pub fn label(self) -> &'static str {
        match self {
            Strategy::Native => "native",
            Strategy::Zigbuild => "zigbuild",
            Strategy::Cross => "cross",
        }
    }
}

/// Which cross-build tools are installed. Split out from the decision so
/// `choose_strategy` stays pure and testable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tools {
    /// Both `cargo-zigbuild` *and* `zig` — zigbuild is a thin driver and is
    /// useless without the compiler it drives.
    zigbuild: bool,
    cross: bool,
}

impl Tools {
    pub fn detect() -> Self {
        Tools {
            zigbuild: on_path("cargo-zigbuild") && on_path("zig"),
            cross: on_path("cross"),
        }
    }
}

fn on_path(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(bin).is_file())
}

/// Pick how to build `target`. Pure — [`Tools`] carries the environment probe.
fn choose_strategy(target: &str, host: &str, tools: &Tools) -> Result<Strategy, String> {
    // Zigbuild first for glibc targets, *including this machine's own*. That
    // looks backwards until you measure it: a native release build on a
    // current-glibc distro links against whatever the builder has (2.39 on the
    // NixOS box this was written on), and that binary dies on the loader of any
    // server older than the builder. Since the payload's entire job is to run on
    // someone else's machine, pinning the floor matters more than avoiding a
    // cross — and zigbuild's output measured GLIBC_2.28 max for both arches
    // against the native build's 2.39.
    if tools.zigbuild && target.ends_with("-linux-gnu") {
        return Ok(Strategy::Zigbuild);
    }
    if target == host {
        return Ok(Strategy::Native);
    }
    if tools.zigbuild {
        return Ok(Strategy::Zigbuild);
    }
    if tools.cross {
        return Ok(Strategy::Cross);
    }
    Err(format!(
        "no way to cross-build for {target} from {host}: install cargo-zigbuild + zig \
         (`nix develop` provides both), or `cross` with a container runtime"
    ))
}

/// The cargo profile every server build uses, defined in the workspace root
/// `Cargo.toml`. Size-tuned, and deliberately not `release` — see the comment on
/// the profile itself.
///
/// This constant is load-bearing **twice**: it is the `--profile` argument, and
/// it is also the directory cargo writes into (`<build-dir>/<target>/<profile>/`).
/// Spelling the two separately is how a build succeeds and then packs a stale
/// binary from the previous profile's directory, so both read this.
pub const SERVER_PROFILE: &str = "server-release";

/// Extra flags for SQLite's bundled C amalgamation, read natively by
/// `libsqlite3-sys` (which declares `rerun-if-env-changed`, so there is no
/// stale-object hazard).
///
/// Everything switched off here is a feature the server cannot reach: its only
/// SQLite use is reading Codex thread titles — one read-only `SELECT` through
/// `LocalBackend::overlay_codex_titles` — and the amalgamation otherwise compiles
/// in full-text search twice over, JSON1, R*Tree and the loadable-extension
/// machinery. Measured at ~326 KiB gzipped, which is real money on a payload
/// carried by every published dashboard.
///
/// Scoped to the nested build rather than exported, so a developer's own
/// `cargo build` is untouched and cannot end up with a differently-featured
/// SQLite than the one CI ships.
///
/// Conservative on purpose: `-U` of `ENABLE` flags is always safe (they are
/// additive), whereas arbitrary `SQLITE_OMIT_*` defines are *not* supported by
/// the prebuilt amalgamation and can miscompile. The three `OMIT`s here are the
/// well-trodden ones. Do not extend this list without checking upstream.
///
/// `-USQLITE_ENABLE_JSON1` is knowingly a **no-op** on the bundled version —
/// JSON has been core since 3.38, so `json_each` is still in the binary and
/// removing it would take `-DSQLITE_OMIT_JSON`. Kept because it costs nothing
/// and still says what we want; listed here so nobody re-discovers it by
/// grepping the output and concluding the trim silently failed.
const SQLITE_TRIM: &str = "-USQLITE_ENABLE_FTS3 -USQLITE_ENABLE_FTS3_PARENTHESIS \
     -USQLITE_ENABLE_FTS5 -USQLITE_ENABLE_JSON1 -USQLITE_ENABLE_RTREE \
     -USQLITE_ENABLE_STAT4 -USQLITE_ENABLE_DBSTAT_VTAB \
     -USQLITE_ENABLE_COLUMN_METADATA -USQLITE_ENABLE_LOAD_EXTENSION \
     -DSQLITE_OMIT_LOAD_EXTENSION -DSQLITE_OMIT_DEPRECATED \
     -DSQLITE_OMIT_SHARED_CACHE";

/// Where a strategy's glibc floor actually comes from, when it isn't the pinned
/// [`GLIBC_FLOOR`] — phrased for the warning `dist` prints beside the payload.
/// `None` means the floor is pinned (or the target has no glibc to pin).
///
/// Only zigbuild pins it. The other two are worth naming separately rather than
/// lumping together as "the builder's glibc": `cross` compiles inside a Linux
/// container, so the floor is that image's, not this machine's — and on a macOS
/// host, where `cross` is the fallback for want of zig, this machine has no
/// glibc at all.
pub fn unpinned_floor(strategy: Strategy, target: &str) -> Option<&'static str> {
    if !target.ends_with("-linux-gnu") {
        return None;
    }
    match strategy {
        Strategy::Zigbuild => None,
        Strategy::Native => Some("this machine's glibc"),
        Strategy::Cross => Some("the glibc in cross's container image for this target"),
    }
}

// =============================================================================
// Building
// =============================================================================

/// The command line a strategy runs. Pure, so the zigbuild glibc suffix is
/// testable without zig installed.
///
/// The build gets its **own** `--target-dir` so cross artifacts for several
/// targets accumulate beside each other without disturbing the workspace's
/// ordinary `target/release`, which the dashboard build owns.
fn build_argv(strategy: Strategy, target: &str, build_dir: &Path) -> (String, Vec<String>) {
    let argv = |verb: &str, tgt: &str| {
        vec![
            verb.to_string(),
            "--profile".to_string(),
            SERVER_PROFILE.to_string(),
            "--locked".to_string(),
            "-p".to_string(),
            SERVER_PKG.to_string(),
            "--target".to_string(),
            tgt.to_string(),
            "--target-dir".to_string(),
            build_dir.display().to_string(),
        ]
    };
    match strategy {
        Strategy::Native => (cargo(), argv("build", target)),
        Strategy::Zigbuild => (cargo(), argv("zigbuild", &zig_target(target))),
        Strategy::Cross => ("cross".to_string(), argv("build", target)),
    }
}

/// Where the nested build leaves the server. Pure, and paired with the
/// `--profile` in [`build_argv`] — cargo names the output directory after the
/// profile, so the two are one decision spelled in two places, and a test holds
/// them together.
fn built_server(build_dir: &Path, target: &str) -> PathBuf {
    build_dir.join(target).join(SERVER_PROFILE).join(SERVER_BIN)
}

/// The cargo that invoked us, so a nested build stays on one toolchain.
fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

/// Extra environment the nested build needs, as `(key, value)` pairs. Pure.
///
/// One entry, and it routes around an upstream bug rather than anything we
/// chose. `libproc` — a transitive dependency of libshpool, so it is in *every*
/// server build — gates its bindgen call on `#[cfg(target_os = "macos")]`
/// **inside build.rs**, where a cfg describes the host, not the target. So on a
/// Mac it runs even while the crate is being compiled for Linux, and bindgen
/// then parses the macOS SDK headers with clang aimed at the Linux target:
/// `error: Unsupported architecture`, and the build dies before it starts.
/// Aiming clang back at the host makes those headers parse, and the bindings it
/// then writes are dead code — libproc's *library* includes them under
/// `cfg(target_os = "macos")`, which this time is the target.
///
/// Only a macOS host has the problem: `cross` builds inside a Linux container,
/// where libproc's build script is the empty one, and a Linux host compiles
/// that same empty one directly.
///
/// Both spellings are set, and which one wins is not ours to decide: bindgen
/// reads `BINDGEN_EXTRA_CLANG_ARGS_<target>` (**dash**-spelled, ahead of the
/// underscored variant and of the plain one), while cargo-zigbuild *also*
/// writes that variable — appending zig's sysroot flags to whatever is already
/// there, which is what makes setting it work rather than get clobbered. The
/// plain one covers a strategy that rewrites nothing. The underscored spelling
/// is deliberately absent: zigbuild sets the dashed one regardless, so a value
/// left only in the underscored one is never the one bindgen reads.
/// `-D_DARWIN_C_SOURCE` is the **third** face of the same bug, and it only
/// shows up once musl is in the target set. Having aimed clang back at the host,
/// the SDK's `net/if.h` still compiles its Apple body out unless
/// `_DARWIN_C_SOURCE` (or `_POSIX_C_SOURCE`) is defined — so `struct if_data`
/// stays a forward declaration and bindgen dies with "field has incomplete
/// type". Defining it restores the full header. (Faces one and two were the
/// missing per-target variable and the dashed-vs-underscored spelling of it.)
/// Everything the nested server build needs in its environment: the SQLite trim,
/// which always applies, plus whatever [`cross_build_env`] adds for this
/// host/target pair. Pure.
fn nested_build_env(target: &str, host: &str) -> Vec<(String, String)> {
    let mut env = vec![("LIBSQLITE3_FLAGS".to_string(), SQLITE_TRIM.to_string())];
    env.extend(cross_build_env(target, host));
    env
}

fn cross_build_env(target: &str, host: &str) -> Vec<(String, String)> {
    if !host.contains("apple-darwin") || target.contains("apple-darwin") {
        return Vec::new();
    }
    let arg = format!("--target={host} -D_DARWIN_C_SOURCE");
    vec![
        (format!("BINDGEN_EXTRA_CLANG_ARGS_{target}"), arg.clone()),
        ("BINDGEN_EXTRA_CLANG_ARGS".to_string(), arg),
    ]
}

/// zigbuild's target spelling: a `*-linux-gnu` triple takes a `.<glibc>` suffix
/// naming the floor to link against. cargo-zigbuild strips the suffix before
/// handing the triple to cargo, so the artifact still lands under the bare
/// triple. Pure.
fn zig_target(target: &str) -> String {
    if target.ends_with("-linux-gnu") {
        format!("{target}.{GLIBC_FLOOR}")
    } else {
        target.to_string()
    }
}

/// The ELF `e_machine` a target must have, for the arch cross-check. `None` for
/// non-ELF targets (Darwin), where the check is skipped.
fn expected_elf_machine(target: &str) -> Option<u16> {
    if !target.contains("-linux-") {
        return None;
    }
    match target.split('-').next()? {
        "x86_64" => Some(0x3e),
        "aarch64" => Some(0xb7),
        _ => None,
    }
}

/// Read `e_machine` out of an ELF header, honouring `EI_DATA` for endianness.
/// `None` if the bytes aren't an ELF image at all. Pure.
fn elf_machine(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 20 || &bytes[..4] != b"\x7fELF" {
        return None;
    }
    let pair = [bytes[18], bytes[19]];
    Some(match bytes[5] {
        2 => u16::from_be_bytes(pair),
        _ => u16::from_le_bytes(pair),
    })
}

/// One packed payload, whatever produced it.
pub struct Payload {
    pub target: String,
    /// Digest of the **uncompressed** binary — what the deploy writes to the
    /// host as its marker, so it identifies the build rather than the archive.
    pub sha256: String,
    /// The uncompressed binary this was packed from. Kept because obtaining a
    /// server is a step in its own right: `cargo xtask prepare-servers` publishes these,
    /// while only the dashboard's build wants the archive.
    pub bin_path: PathBuf,
    /// The xz archive the dashboard `include_bytes!`es.
    pub packed_path: PathBuf,
    pub raw_len: u64,
    pub packed_len: u64,
    pub provenance: Provenance,
    /// False when the binary was byte-identical to the last one packed and the
    /// existing archive was reused.
    pub repacked: bool,
}

/// This machine's target triple, from `rustc -vV`.
pub fn host_triple() -> Result<String, String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .map_err(|e| format!("running `rustc -vV`: {e}"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(|h| h.trim().to_string())
        .ok_or_else(|| "`rustc -vV` printed no host line".to_string())
}

/// Cross-build `SERVER_PKG` for `target` and pack the `SERVER_BIN` it produces.
///
/// `root` is the workspace root, `build_dir` a directory this owns entirely.
pub fn build(
    root: &Path,
    build_dir: &Path,
    target: &str,
    host: &str,
    tools: &Tools,
) -> Result<Payload, String> {
    let strategy = choose_strategy(target, host, tools)?;
    let (program, args) = build_argv(strategy, target, build_dir);

    println!("  {} {}", program, args.join(" "));
    run(root, &program, &args, &nested_build_env(target, host))?;

    let artifact = built_server(build_dir, target);
    let raw = std::fs::read(&artifact).map_err(|e| {
        format!(
            "reading {} after a successful build: {e}",
            artifact.display()
        )
    })?;
    verify_arch(&raw, target, &artifact.display().to_string())?;
    pack_binary(
        build_dir,
        target,
        &artifact,
        &raw,
        Provenance::Built(strategy),
    )
}

/// The binaries a Tower install consists of, in the order the dashboard
/// expects them (`tower_archive::BINARIES`).
pub const TOWER_BINARIES: &[&str] = &["tower-cli", "tower", "tower-terminal-pool"];

/// The package in Tower's workspace that builds [`TOWER_BINARIES`].
const TOWER_PKG: &str = "tower";

const TOWER_PROFILE: &str = "tower-release";
const TOWER_XZ_PRESET: u32 = 9;

// Tower owns a writable database. Keep STAT4's query-planner statistics and
// SQLite's built-in JSON and hooks; trim only facilities Tower does not use.
const TOWER_SQLITE_TRIM: &str = "-USQLITE_ENABLE_FTS3 -USQLITE_ENABLE_FTS3_PARENTHESIS \
    -USQLITE_ENABLE_FTS5 -USQLITE_ENABLE_RTREE -USQLITE_ENABLE_DBSTAT_VTAB \
    -USQLITE_ENABLE_COLUMN_METADATA -USQLITE_ENABLE_LOAD_EXTENSION \
    -DSQLITE_OMIT_LOAD_EXTENSION -DSQLITE_OMIT_DEPRECATED -DSQLITE_OMIT_SHARED_CACHE";

/// Cross-build Tower for `target` from `source`, the checkout of the Tower
/// revision the dashboard links, and pack [`TOWER_BINARIES`] together.
///
/// Built with a distribution-only profile and Tower's lockfile,
/// with the same strategy choice as a server: zigbuild pins the glibc floor.
pub fn build_tower(
    source: &TowerSource,
    target: &str,
    host: &str,
    tools: &Tools,
) -> Result<Payload, String> {
    let strategy = choose_strategy(target, host, tools)?;
    let build_dir = &source.build_dir;
    let (program, args) = tower_build_argv(strategy, source, target);
    let mut env = cross_build_env(target, host);
    // Keep intermediate rlibs in the same namespace even when Cargo's
    // build.build-dir is configured independently of --target-dir.
    env.push((
        "CARGO_BUILD_BUILD_DIR".into(),
        build_dir.display().to_string(),
    ));
    env.push(("LIBSQLITE3_FLAGS".into(), TOWER_SQLITE_TRIM.into()));
    println!("  {} {}", program, args.join(" "));
    run(&source.root, &program, &args, &env)?;

    let mut binaries = Vec::new();
    for binary in TOWER_BINARIES {
        let artifact = build_dir.join(target).join(TOWER_PROFILE).join(binary);
        let raw = std::fs::read(&artifact).map_err(|e| {
            format!(
                "reading {} after a successful build: {e}",
                artifact.display()
            )
        })?;
        verify_arch(&raw, target, &artifact.display().to_string())?;
        binaries.push((*binary, raw));
    }
    let raw = tower_tar(&binaries)?;
    let artifact = build_dir.join(target).join(TOWER_PROFILE).join("tower.tar");
    if !std::fs::read(&artifact).is_ok_and(|old| old == raw) {
        std::fs::write(&artifact, &raw).map_err(|e| e.to_string())?;
    }
    let sha256 = hex(&Sha256::digest(&raw));
    // These combined payloads exceed preset 6's 8 MiB dictionary. Preset 9
    // shares up to 64 MiB across companions; the dashboard pays that memory
    // cost only while unpacking a deployment.
    let (packed_path, packed_len, repacked) =
        pack_with_preset(build_dir, target, &raw, &sha256, TOWER_XZ_PRESET)?;
    Ok(Payload {
        target: target.into(),
        sha256,
        bin_path: artifact,
        packed_path,
        raw_len: raw.len() as u64,
        packed_len,
        provenance: Provenance::Built(strategy),
        repacked,
    })
}

fn tower_build_argv(
    strategy: Strategy,
    source: &TowerSource,
    target: &str,
) -> (String, Vec<String>) {
    let (program, verb, triple) = match strategy {
        Strategy::Native => (cargo(), "build", target.to_string()),
        Strategy::Zigbuild => (cargo(), "zigbuild", zig_target(target)),
        Strategy::Cross => ("cross".to_string(), "build", target.to_string()),
    };
    let args: Vec<String> = [
        verb,
        "--profile",
        TOWER_PROFILE,
        "--config",
        "profile.tower-release.inherits=\"release\"",
        "--config",
        "profile.tower-release.opt-level=3",
        "--config",
        "profile.tower-release.lto=\"fat\"",
        "--config",
        "profile.tower-release.codegen-units=1",
        "--config",
        "profile.tower-release.strip=true",
        "--config",
        "profile.tower-release.panic=\"unwind\"",
        "--locked",
        // The package's own manifest rather than `-p`: Tower's workspace also
        // depends on an unrelated crate named `tower`, which makes `-p` ambiguous.
        "--manifest-path",
        &source
            .root
            .join("crates")
            .join(TOWER_PKG)
            .join("Cargo.toml")
            .display()
            .to_string(),
        "--target",
        &triple,
        "--target-dir",
        &source.build_dir.display().to_string(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    (program, args)
}

/// Fixed names, order and metadata make identity independent of build mtimes.
fn tower_tar(binaries: &[(&str, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, bytes) in binaries {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, name, bytes.as_slice())
            .map_err(|e| e.to_string())?;
    }
    archive.into_inner().map_err(|e| e.to_string())
}

/// The root of the Tower checkout the dashboard at `root` depends on, from
/// `cargo metadata`: the workspace holding its `tower-launcher` package. So a
/// bundled Tower is always the revision `Cargo.lock` pins for the library.
pub fn tower_source(root: &Path, cache_root: &Path) -> Result<TowerSource, String> {
    let out = Command::new(cargo())
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--manifest-path",
        ])
        .arg(root.join("Cargo.toml"))
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("running `cargo metadata`: {e}"))?;
    if !out.status.success() {
        return Err(format!("`cargo metadata` failed ({})", out.status));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("reading `cargo metadata`: {e}"))?;
    TowerSource::from_metadata(&metadata, cache_root)
}

pub struct TowerSource {
    pub root: PathBuf,
    build_dir: PathBuf,
}

impl TowerSource {
    fn from_metadata(metadata: &serde_json::Value, cache_root: &Path) -> Result<Self, String> {
        let package = metadata["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|package| package["name"] == "tower-launcher")
            .ok_or("the dashboard does not depend on tower-launcher")?;
        let manifest = package["manifest_path"]
            .as_str()
            .ok_or("tower-launcher metadata has no manifest path")?;
        // `<root>/crates/tower-launcher/Cargo.toml`
        let root = Path::new(manifest)
            .ancestors()
            .nth(3)
            .ok_or_else(|| format!("unexpected tower-launcher manifest {manifest}"))?;
        if !root
            .join("crates")
            .join(TOWER_PKG)
            .join("Cargo.toml")
            .is_file()
        {
            return Err(format!(
                "{} holds no `{TOWER_PKG}` package to build",
                root.display()
            ));
        }
        // Cargo fingerprints nested workspace crates relative to their root.
        // Key the build directory by the full git source ID (including the
        // resolved commit) so another checkout's rlibs cannot look fresh.
        // Path overrides have no source ID, so use their manifest path.
        let identity = package["source"].as_str().unwrap_or(manifest);
        Ok(Self {
            root: root.to_path_buf(),
            build_dir: cache_root.join(hex(&Sha256::digest(identity.as_bytes()))),
        })
    }
}

/// Pack a server binary the caller already has.
///
/// The escape hatch for anything the other two sources don't cover — a binary
/// built by some other pipeline, one pulled from an internal artifact store, or
/// the ones a CI job just downloaded. Nothing is assumed about how it was
/// produced beyond it being for `target`, which the arch check confirms.
pub fn from_file(build_dir: &Path, target: &str, path: &Path) -> Result<Payload, String> {
    let raw = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    verify_arch(&raw, target, &path.display().to_string())?;
    pack_binary(build_dir, target, path, &raw, Provenance::Local)
}

// =============================================================================
// Downloading a published server
// =============================================================================

/// Download a published `miao-server` for `target` and pack it.
///
/// The point of this source is that a bundled dashboard no longer needs a cross
/// toolchain — or the server's sources — to be built. It needs `curl` and `tar`,
/// which every macOS and Linux box has, and a release that published servers.
///
/// The bytes are **not** checksummed against an expected digest, because there
/// is nothing to check one against: the URL is the assertion. What guards the
/// far end instead is the deploy path, which stages the binary on the host and
/// runs it there before moving it into place, so a wrong-ABI or truncated
/// payload fails on the host rather than becoming the server it invokes.
pub fn fetch(build_dir: &Path, target: &str, version: &str, base: &str) -> Result<Payload, String> {
    let version = version.trim().trim_start_matches('v');
    let url = release_url(base, version, target);

    // A fresh directory per fetch: `tar` extracts over whatever is there, so a
    // failed download followed by a successful extract of the *previous* archive
    // would silently pack a stale binary.
    let dir = build_dir.join("fetched").join(target);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let tgz = dir.join("server.tar.gz");

    println!("  curl {url}");
    run_quiet(
        "curl",
        &[
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            // Redirects are followed, so pin the scheme on every hop rather than
            // trusting the one in the URL we started from.
            "--proto",
            "=https",
            "--tlsv1.2",
            "--output",
            &tgz.display().to_string(),
            &url,
        ],
    )
    .map_err(|e| annotate_fetch_failure(e, version, target))?;

    let (bin, raw) = unpack_server(&tgz, &dir, target, &url)?;
    pack_binary(
        build_dir,
        target,
        &bin,
        &raw,
        Provenance::Fetched {
            version: version.to_string(),
        },
    )
}

/// Extract the server out of a release archive and read it back.
///
/// Split from [`fetch`] because this half is where the judgement is — what the
/// archive is allowed to contain, and what the bytes must be — while the download
/// is one `curl` invocation. A test can hand this a hostile tarball; it cannot
/// hand `curl` a hostile release.
///
/// `whence` names the archive's origin in errors (a URL, in the one real caller).
fn unpack_server(
    archive: &Path,
    into: &Path,
    target: &str,
    whence: &str,
) -> Result<(PathBuf, Vec<u8>), String> {
    // Naming the member explicitly is the extraction guard: only an entry called
    // exactly `miao-server` comes out, so a `../` path in the archive has
    // nothing to land on. The owner/permission flags are the non-root defaults,
    // stated so a run as root can't restore an archived uid or a setuid bit.
    run_quiet(
        "tar",
        &[
            "-xzf",
            &archive.display().to_string(),
            "-C",
            &into.display().to_string(),
            "--no-same-owner",
            "--no-same-permissions",
            SERVER_BIN,
        ],
    )?;

    let bin = into.join(SERVER_BIN);
    // tar extracts whatever kind of entry the archive names, symlinks included —
    // and reading through one would pack a file from outside the staging dir, or
    // from outside this machine's idea of what we asked for.
    if bin.is_symlink() || !bin.is_file() {
        return Err(format!(
            "{whence} did not yield a regular file at {SERVER_BIN}"
        ));
    }
    let raw = std::fs::read(&bin).map_err(|e| format!("reading {}: {e}", bin.display()))?;
    verify_arch(&raw, target, whence)?;
    Ok((bin, raw))
}

/// Turn curl's exit into something that says what to do next. Pure.
///
/// A 404 is by far the likeliest failure and it has two quite different causes:
/// the release predates servers being published at all, or it published them but
/// not for this architecture. Neither is obvious from "HTTP 404", and the first
/// has a specific answer — build them instead.
fn annotate_fetch_failure(err: String, version: &str, target: &str) -> String {
    if !err.contains("404") {
        return err;
    }
    format!(
        "{err}\n  v{version} publishes no miao-server for {target}. \
         Releases before servers were published as their own assets carry none at \
         all — use `--from build` (needs cargo-zigbuild + zig; `nix develop` \
         provides both), or `--server {target}=<path>` if you already have one."
    )
}

/// The release asset a [`fetch`] pulls. Pure, so the naming contract with the
/// release workflow is pinned by a test rather than by a successful download.
pub fn release_url(base: &str, version: &str, target: &str) -> String {
    let version = version.trim().trim_start_matches('v');
    let base = base.trim_end_matches('/');
    format!("{base}/v{version}/{SERVER_BIN}-v{version}-{target}.tar.gz")
}

// =============================================================================
// Packing
// =============================================================================

/// Digest, compress, and record a server binary — the tail every source shares.
///
/// Split out so the three of them differ only in how the bytes arrive: anything
/// that produces a `miao-server` for `target` becomes a payload here,
/// and nothing downstream can tell which one did.
pub fn pack_binary(
    build_dir: &Path,
    target: &str,
    bin_path: &Path,
    raw: &[u8],
    provenance: Provenance,
) -> Result<Payload, String> {
    let sha256 = hex(&Sha256::digest(raw));
    let (packed_path, packed_len, repacked) = pack(build_dir, target, raw, &sha256)?;
    Ok(Payload {
        target: target.to_string(),
        sha256,
        bin_path: bin_path.to_path_buf(),
        packed_path,
        raw_len: raw.len() as u64,
        packed_len,
        provenance,
        repacked,
    })
}

/// Confirm a binary is for the architecture it claims.
///
/// A cross that silently produced a host binary — or a release asset fetched for
/// the wrong triple — would upload cleanly and then fail to exec on the remote,
/// which is a confusing place to learn about it. The ELF header says which arch
/// it is without running anything. `whence` names the source in the error, since
/// by this point it could be a build product, a path, or a URL.
fn verify_arch(raw: &[u8], target: &str, whence: &str) -> Result<(), String> {
    let Some(expected) = expected_elf_machine(target) else {
        return Ok(());
    };
    let found = elf_machine(raw).ok_or_else(|| format!("{whence} is not an ELF binary"))?;
    if found != expected {
        return Err(format!(
            "{whence} is ELF e_machine {found:#06x}, expected {expected:#06x} for {target} \
             (wrong architecture for this payload)"
        ));
    }
    Ok(())
}

/// The xz preset payloads are compressed at.
///
/// **6, not 9, and that is not a compromise** — on a ~4.7 MB server the two emit
/// byte-identical output, because an LZMA dictionary larger than the input buys
/// nothing and 6's is already 8 MiB. What 9 *would* change is the decoder: xz
/// records the dictionary size in the stream header, so `xz -9` obliges every
/// dashboard to allocate 64 MiB to unpack, against 9 MiB here. Measured on the
/// x86-64 glibc payload: both 1,675,744 bytes, 65 MiB vs 9 MiB to decode.
///
/// Raise it only if a payload ever exceeds 8 MiB *and* the ratio measurably
/// improves — never on the assumption that a bigger number compresses better.
///
/// No BCJ/x86 filter, which would otherwise be the obvious win on executables:
/// `lzma-rs`, the pure-Rust decoder on the dashboard side, implements LZMA2 only.
/// A filtered stream would pack smaller here and fail to unpack there.
const XZ_PRESET: u32 = 6;

/// Compress `raw` into the build directory, reusing the previous archive when
/// the binary hasn't changed. Returns the archive, its size, and whether it was
/// (re)written.
fn pack(
    build_dir: &Path,
    target: &str,
    raw: &[u8],
    sha256: &str,
) -> Result<(PathBuf, u64, bool), String> {
    pack_with_preset(build_dir, target, raw, sha256, XZ_PRESET)
}

fn pack_with_preset(
    build_dir: &Path,
    target: &str,
    raw: &[u8],
    sha256: &str,
    preset: u32,
) -> Result<(PathBuf, u64, bool), String> {
    let dir = build_dir.join("packed");
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let packed_path = dir.join(format!("{target}.xz"));
    let stamp = dir.join(format!("{target}.sha256"));

    // The stamp records the digest of the *binary* the archive was made from, so
    // a cache hit means the bytes we are about to embed are the bytes cargo just
    // produced — not merely that some archive exists.
    let identity = format!("{sha256}\nxz-preset={preset}\n");
    if std::fs::read_to_string(&stamp).is_ok_and(|s| s == identity)
        && let Ok(meta) = std::fs::metadata(&packed_path)
    {
        return Ok((packed_path, meta.len(), false));
    }

    let mut enc = XzEncoder::new(Vec::new(), preset);
    enc.write_all(raw).map_err(|e| format!("xz: {e}"))?;
    let packed = enc.finish().map_err(|e| format!("xz: {e}"))?;

    // Write the archive first and the stamp only once it has landed, so an
    // interrupted run leaves a stale-looking cache rather than a stamp promising
    // an archive that isn't there.
    let tmp = dir.join(format!(".{target}.xz.tmp"));
    std::fs::write(&tmp, &packed).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &packed_path).map_err(|e| format!("renaming {}: {e}", tmp.display()))?;
    std::fs::write(&stamp, identity).map_err(|e| format!("writing {}: {e}", stamp.display()))?;

    Ok((packed_path, packed.len() as u64, true))
}

// =============================================================================
// Running a command
// =============================================================================

/// Run the nested cargo, with its output going straight to the terminal.
///
/// The environment is inherited except for the flags aimed at the *outer* build:
/// `RUSTFLAGS` meant for the dashboard (`-C target-cpu=native`, a lint level, a
/// custom linker) would be silently wrong for a cross, and `CARGO_BUILD_TARGET`
/// would override the `--target` just computed. `env` adds what the cross itself
/// needs — see [`cross_build_env`].
fn run(
    root: &Path,
    program: &str,
    args: &[String],
    env: &[(String, String)],
) -> Result<(), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(root)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_TARGET_DIR")
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("spawning `{program}`: {e}"))?;
    if status.success() {
        return Ok(());
    }
    Err(format!("`{program} {}` failed ({status})", args.join(" ")))
}

/// Run a helper that should say nothing when it works, capturing its output so a
/// failure reports what it actually said.
///
/// `curl` and `tar` are the only two, and both are quiet on success — so
/// inheriting stdio the way [`run`] does would print nothing useful and lose the
/// message that matters. A missing binary is reported as itself rather than as
/// an opaque spawn error, because "no curl on this machine" and "that release
/// has no server for this target" are different problems with different fixes.
fn run_quiet(program: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(program).args(args).output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("`{program}` is not installed, and fetching a released server needs it")
        } else {
            format!("spawning `{program}`: {e}")
        }
    })?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "`{program}` failed ({}){}",
        out.status,
        match stderr.trim() {
            "" => String::new(),
            msg => format!(": {msg}"),
        }
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A byte count for the build log, in MiB or KiB.
pub fn human(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tower_builds_reuse_artifacts_only_for_the_same_pin() {
        let fixture = std::env::temp_dir().join(format!("cm-tower-pins-{}", std::process::id()));
        let cache = fixture.join("cm-tower-build");
        let target_dir = |checkout: &str, revision: &str| {
            let root = fixture.join(checkout);
            let package = root.join("crates/tower");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("Cargo.toml"), "").unwrap();
            let metadata = serde_json::json!({"packages": [{
                "name": "tower-launcher",
                "version": "0.1.0",
                "source": format!("git+https://example.org/tower?branch=main#{revision}"),
                "manifest_path": root.join("crates/tower-launcher/Cargo.toml")
            }]});
            let source = TowerSource::from_metadata(&metadata, &cache).unwrap();
            let (_, args) = tower_build_argv(Strategy::Zigbuild, &source, OTHER);
            let flag = args.iter().position(|arg| arg == "--target-dir").unwrap();
            PathBuf::from(&args[flag + 1])
        };

        // Cargo's checkout suffix can be abbreviated. Even matching prefixes
        // and identical crate versions must keep the two sets of rlibs apart.
        let first = "abcdeff000000000000000000000000000000001";
        let second = "abcdeff000000000000000000000000000000002";
        let old = target_dir("first", first);
        let new = target_dir("second", second);
        assert_ne!(old, new);
        assert_ne!(new, cache, "keep pre-fix artifacts outside the new build");
        assert_eq!(old, target_dir("second", first));
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn tower_profile_preserves_speed_and_unwinding_for_every_strategy() {
        let source = TowerSource {
            root: "/source".into(),
            build_dir: "/build".into(),
        };
        for strategy in [Strategy::Native, Strategy::Zigbuild, Strategy::Cross] {
            let (_, args) = tower_build_argv(strategy, &source, "x86_64-unknown-linux-gnu");
            let profile = args.windows(2).find(|pair| pair[0] == "--profile").unwrap();
            assert_eq!(profile[1], TOWER_PROFILE);
            for setting in [
                "profile.tower-release.opt-level=3",
                "profile.tower-release.lto=\"fat\"",
                "profile.tower-release.codegen-units=1",
                "profile.tower-release.panic=\"unwind\"",
            ] {
                assert!(
                    args.windows(2)
                        .any(|pair| pair[0] == "--config" && pair[1] == setting)
                );
            }
        }
        for retained in ["STAT4", "JSON", "HOOK"] {
            assert!(!TOWER_SQLITE_TRIM.contains(retained));
        }
    }

    #[test]
    fn tower_archive_round_trips_through_the_deployment_decoder() {
        assert_eq!(TOWER_BINARIES, crate::tower_archive::BINARIES);
        let dir = std::env::temp_dir().join(format!("cm-tower-pack-{}", std::process::id()));
        let binaries: Vec<_> = TOWER_BINARIES
            .iter()
            .map(|name| (*name, name.as_bytes().repeat(4096)))
            .collect();
        let raw = tower_tar(&binaries).unwrap();
        assert_eq!(raw, tower_tar(&binaries).unwrap());
        let sha = hex(&Sha256::digest(&raw));
        let (path, len, _) = pack_with_preset(&dir, "t", &raw, &sha, TOWER_XZ_PRESET).unwrap();
        let packed = std::fs::read(&path).unwrap();
        assert!(len < raw.len() as u64 / 4);
        assert_eq!(
            crate::tower_archive::decode(&packed, &sha).unwrap(),
            binaries
        );
        assert!(crate::tower_archive::decode(&packed, &"0".repeat(64)).is_err());
        assert!(crate::tower_archive::decode(&packed[..packed.len() / 2], &sha).is_err());
        let (_, _, repacked) = pack_with_preset(&dir, "t", &raw, &sha, TOWER_XZ_PRESET).unwrap();
        assert!(!repacked);
        let (_, _, changed_recipe) = pack_with_preset(&dir, "t", &raw, &sha, 6).unwrap();
        assert!(changed_recipe);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tower_decoder_rejects_incomplete_duplicate_and_unexpected_members() {
        fn rejects(raw: Vec<u8>) {
            let sha = hex(&Sha256::digest(&raw));
            let mut encoder = XzEncoder::new(Vec::new(), TOWER_XZ_PRESET);
            encoder.write_all(&raw).unwrap();
            assert!(crate::tower_archive::decode(&encoder.finish().unwrap(), &sha).is_err());
        }
        let binaries: Vec<_> = TOWER_BINARIES
            .iter()
            .map(|name| (*name, b"binary".to_vec()))
            .collect();
        rejects(tower_tar(&binaries[..2]).unwrap());
        let mut duplicate = binaries.clone();
        duplicate.push(binaries[0].clone());
        rejects(tower_tar(&duplicate).unwrap());
        let mut unexpected = binaries.clone();
        unexpected[0].0 = "other";
        rejects(tower_tar(&unexpected).unwrap());
        unexpected[0].0 = "directory/tower-cli";
        rejects(tower_tar(&unexpected).unwrap());
        let mut empty = binaries;
        empty[0].1.clear();
        rejects(tower_tar(&empty).unwrap());
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, "tower-cli", "/outside")
            .unwrap();
        rejects(tar.into_inner().unwrap());
    }

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const OTHER: &str = "aarch64-unknown-linux-gnu";

    #[test]
    fn the_host_target_falls_back_to_native_without_zig() {
        let none = Tools::default();
        assert_eq!(
            choose_strategy(HOST, HOST, &none).unwrap(),
            Strategy::Native
        );
    }

    /// Only zigbuild pins the floor, and the other two miss it for different
    /// reasons — `cross` builds in a container, so blaming "this machine's
    /// glibc" would be wrong, and on a macOS host there is no such thing.
    #[test]
    fn the_floor_warning_names_where_the_floor_actually_came_from() {
        assert_eq!(unpinned_floor(Strategy::Zigbuild, OTHER), None);
        assert_eq!(
            unpinned_floor(Strategy::Native, HOST),
            Some("this machine's glibc")
        );
        assert!(
            unpinned_floor(Strategy::Cross, OTHER)
                .is_some_and(|s| s.contains("container") && !s.contains("this machine")),
            "cross builds in a container, not against the builder's libc"
        );
        // A target with no glibc has no floor to miss.
        assert_eq!(
            unpinned_floor(Strategy::Native, "aarch64-apple-darwin"),
            None
        );
        assert_eq!(
            unpinned_floor(Strategy::Zigbuild, "x86_64-unknown-linux-musl"),
            None
        );
    }

    /// The macOS case the `cross` fallback exists for: no zig, so a Linux
    /// payload has to come out of a container — and with neither tool installed
    /// the error names both.
    #[test]
    fn a_mac_building_for_linux_falls_back_to_cross_or_says_why_it_cannot() {
        const MAC: &str = "aarch64-apple-darwin";
        let only_cross = Tools {
            zigbuild: false,
            cross: true,
        };
        assert_eq!(
            choose_strategy(OTHER, MAC, &only_cross).unwrap(),
            Strategy::Cross
        );
        let msg = choose_strategy(OTHER, MAC, &Tools::default()).unwrap_err();
        assert!(msg.contains("cargo-zigbuild"), "{msg}");
        assert!(msg.contains("cross"), "{msg}");
    }

    #[test]
    fn zigbuild_wins_even_for_the_host_target_because_of_the_glibc_floor() {
        let zig = Tools {
            zigbuild: true,
            cross: false,
        };
        assert_eq!(
            choose_strategy(HOST, HOST, &zig).unwrap(),
            Strategy::Zigbuild
        );
        // …but only where a floor is the payoff: a non-glibc host target still
        // builds natively rather than routing through zig for nothing.
        assert_eq!(
            choose_strategy("aarch64-apple-darwin", "aarch64-apple-darwin", &zig).unwrap(),
            Strategy::Native
        );
    }

    #[test]
    fn a_cross_prefers_zigbuild_then_cross_then_explains_itself() {
        let both = Tools {
            zigbuild: true,
            cross: true,
        };
        assert_eq!(
            choose_strategy(OTHER, HOST, &both).unwrap(),
            Strategy::Zigbuild
        );
        let only_cross = Tools {
            zigbuild: false,
            cross: true,
        };
        assert_eq!(
            choose_strategy(OTHER, HOST, &only_cross).unwrap(),
            Strategy::Cross
        );
        let msg = choose_strategy(OTHER, HOST, &Tools::default()).unwrap_err();
        assert!(msg.contains("cargo-zigbuild"), "{msg}");
        assert!(msg.contains(OTHER), "{msg}");
    }

    #[test]
    fn a_mac_host_aims_bindgen_back_at_itself_for_a_linux_target() {
        // libproc's build script reads the macOS SDK headers whenever the
        // *host* is a Mac, so a Linux target has to hand clang a Mac triple or
        // they don't parse. Both spellings, since bindgen prefers the
        // target-suffixed one and cargo-zigbuild appends to it.
        let mac = "aarch64-apple-darwin";
        let env = cross_build_env(OTHER, mac);
        let expected = format!("--target={mac} -D_DARWIN_C_SOURCE");
        assert_eq!(
            env,
            vec![
                (
                    format!("BINDGEN_EXTRA_CLANG_ARGS_{OTHER}"),
                    expected.clone()
                ),
                ("BINDGEN_EXTRA_CLANG_ARGS".to_string(), expected),
            ]
        );

        // `-D_DARWIN_C_SOURCE` is not decoration: without it the SDK's
        // `net/if.h` compiles its Apple body out, `struct if_data` stays a
        // forward declaration, and bindgen fails with "field has incomplete
        // type" — which is how the musl targets first refused to cross-build
        // from a Mac even with the triple already aimed correctly.
        let musl = cross_build_env("x86_64-unknown-linux-musl", mac);
        assert!(
            musl.iter().all(|(_, v)| v.contains("-D_DARWIN_C_SOURCE")),
            "{musl:?}"
        );

        // A Linux host compiles libproc's *empty* build script, and a Mac
        // building for itself was never confused about its own headers —
        // neither needs the override, and setting it would only be a way to
        // break a future bindgen user that genuinely wants the target.
        assert!(cross_build_env(OTHER, HOST).is_empty());
        assert!(cross_build_env(mac, mac).is_empty());
    }

    #[test]
    fn only_linux_gnu_targets_take_a_glibc_floor() {
        assert_eq!(zig_target(OTHER), format!("{OTHER}.{GLIBC_FLOOR}"));
        assert_eq!(
            zig_target("x86_64-unknown-linux-musl"),
            "x86_64-unknown-linux-musl"
        );
        assert_eq!(zig_target("aarch64-apple-darwin"), "aarch64-apple-darwin");
    }

    #[test]
    fn the_build_argv_matches_the_strategy_and_keeps_its_own_build_dir() {
        let dir = Path::new("/w/target/cm-server-build");

        let (prog, args) = build_argv(Strategy::Zigbuild, OTHER, dir);
        assert!(prog.contains("cargo"));
        assert_eq!(args[0], "zigbuild");
        assert!(args.contains(&format!("{OTHER}.{GLIBC_FLOOR}")));

        let (prog, args) = build_argv(Strategy::Cross, OTHER, dir);
        assert_eq!(prog, "cross");
        assert_eq!(args[0], "build");
        // `cross` runs in its own container and knows nothing about glibc floors.
        assert!(args.contains(&OTHER.to_string()));

        let (_, args) = build_argv(Strategy::Native, HOST, dir);
        assert_eq!(args[0], "build");
        assert!(args.contains(&SERVER_PKG.to_string()));

        // Every strategy builds into the directory it was handed, so cross
        // artifacts never land in the workspace's own `target/release`.
        for s in [Strategy::Native, Strategy::Zigbuild, Strategy::Cross] {
            let (_, args) = build_argv(s, OTHER, dir);
            let at = args.iter().position(|a| a == "--target-dir").unwrap();
            assert_eq!(args[at + 1], dir.display().to_string());
        }
    }

    /// The `--profile` the build runs under and the directory the artifact is
    /// read back from are the same string, and cargo is what couples them.
    ///
    /// Getting this wrong does not fail the build. Cargo writes to
    /// `<dir>/<target>/<profile>/`, so a mismatched pair reads whichever binary
    /// happened to be at the old path — nothing on a clean CI runner (a clear
    /// error), but locally a stale artifact from a previous profile, silently
    /// packed and shipped. `--release` is also still spelled `release` on disk,
    /// which is exactly why swapping to a custom profile is easy to half-do.
    #[test]
    fn the_build_profile_and_the_artifact_directory_agree() {
        let dir = Path::new("/w/target/cm-server-build");
        for s in [Strategy::Native, Strategy::Zigbuild, Strategy::Cross] {
            let (_, args) = build_argv(s, OTHER, dir);
            let at = args
                .iter()
                .position(|a| a == "--profile")
                .expect("every strategy names a profile");
            assert_eq!(args[at + 1], SERVER_PROFILE);
            // And no `--release`, which would silently win or conflict.
            assert!(!args.contains(&"--release".to_string()), "{args:?}");
        }
        assert_eq!(
            built_server(dir, OTHER),
            dir.join(OTHER).join(SERVER_PROFILE).join(SERVER_BIN),
        );
    }

    /// The SQLite trim reaches the nested build on every host/target pair, not
    /// just the cross ones — it rides in the same env vector as a macOS-only
    /// bindgen workaround, which is an easy place for it to end up conditional.
    #[test]
    fn the_sqlite_trim_is_set_for_every_host_and_target() {
        for (target, host) in [(OTHER, HOST), (HOST, HOST), (OTHER, "aarch64-apple-darwin")] {
            let env = nested_build_env(target, host);
            let flags = env
                .iter()
                .find(|(k, _)| k == "LIBSQLITE3_FLAGS")
                .unwrap_or_else(|| panic!("no LIBSQLITE3_FLAGS for {target} on {host}"));
            // The two shapes that matter: `-U` of an additive ENABLE flag, and
            // the load-extension pair that must be switched off on both sides.
            assert!(flags.1.contains("-USQLITE_ENABLE_FTS5"), "{}", flags.1);
            assert!(
                flags.1.contains("-DSQLITE_OMIT_LOAD_EXTENSION"),
                "{}",
                flags.1
            );
        }
    }

    /// The URL shape is a contract with the release workflow, which names its
    /// server assets by hand. A test is the only thing that keeps the two ends
    /// together without a successful download to prove it.
    #[test]
    fn the_release_url_matches_what_the_workflow_publishes() {
        assert_eq!(
            release_url(RELEASE_BASE, "0.2.1", OTHER),
            "https://github.com/hyperlogue/captain-miao/releases/download/v0.2.1/\
             miao-server-v0.2.1-aarch64-unknown-linux-gnu.tar.gz"
        );
        // A version is accepted in either spelling, so `--server-source
        // release:v0.2.1` and `release:0.2.1` cannot resolve differently.
        assert_eq!(
            release_url(RELEASE_BASE, "v0.2.1", HOST),
            release_url(RELEASE_BASE, "0.2.1", HOST)
        );
        // A mirror is pointed at by base alone, with or without a trailing slash.
        assert_eq!(
            release_url("https://mirror.example/dl/", "0.2.1", HOST),
            release_url("https://mirror.example/dl", "0.2.1", HOST)
        );
        assert!(
            release_url("https://mirror.example/dl", "0.2.1", HOST)
                .starts_with("https://mirror.example/dl/v0.2.1/")
        );
    }

    /// A 404 is the likeliest fetch failure and the least self-explanatory, so
    /// it gets an answer rather than an HTTP status. Anything else is passed
    /// through — curl already said it better than we could.
    #[test]
    fn a_missing_release_asset_says_what_to_do_instead() {
        let msg = annotate_fetch_failure("curl: (22) … error: 404".into(), "0.2.1", OTHER);
        assert!(msg.contains("404"), "{msg}");
        assert!(msg.contains("v0.2.1"), "{msg}");
        assert!(msg.contains(OTHER), "{msg}");
        assert!(msg.contains("--from build"), "{msg}");

        let other = "curl: (6) Could not resolve host".to_string();
        assert_eq!(annotate_fetch_failure(other.clone(), "0.2.1", OTHER), other);
    }

    /// Only a build we performed knows how it was linked. A fetched or
    /// caller-supplied binary must not be described as if we had chosen its
    /// strategy — which is what would happen if the floor warning defaulted.
    #[test]
    fn provenance_reports_a_strategy_only_for_builds_we_ran() {
        assert_eq!(
            Provenance::Built(Strategy::Zigbuild).strategy(),
            Some(Strategy::Zigbuild)
        );
        assert_eq!(Provenance::Local.strategy(), None);
        assert_eq!(
            Provenance::Fetched {
                version: "0.2.1".into()
            }
            .strategy(),
            None
        );
        assert!(
            Provenance::Fetched {
                version: "0.2.1".into()
            }
            .label()
            .contains("0.2.1"),
            "a fetched payload has to say which release it came from"
        );
    }

    /// The arch check is the one thing every source shares, and the reason it
    /// exists is that the failure it catches otherwise surfaces on someone
    /// else's machine.
    #[test]
    fn the_arch_check_names_its_source_and_skips_targets_it_cannot_judge() {
        let mut arm = vec![0u8; 24];
        arm[..4].copy_from_slice(b"\x7fELF");
        arm[5] = 1;
        arm[18] = 0xb7;

        assert!(verify_arch(&arm, OTHER, "x").is_ok());
        let msg = verify_arch(&arm, HOST, "https://example/asset.tar.gz").unwrap_err();
        assert!(msg.contains("https://example/asset.tar.gz"), "{msg}");
        assert!(msg.contains("0x00b7"), "{msg}");

        assert!(verify_arch(b"not an elf", HOST, "y").is_err());
        // Darwin has no ELF header to read, so there is nothing to check.
        assert!(verify_arch(b"not an elf", "aarch64-apple-darwin", "y").is_ok());
    }

    #[test]
    fn elf_machine_reads_both_endiannesses_and_rejects_non_elf() {
        let mut hdr = vec![0u8; 24];
        hdr[..4].copy_from_slice(b"\x7fELF");
        hdr[5] = 1; // little-endian
        hdr[18] = 0xb7;
        assert_eq!(elf_machine(&hdr), Some(0xb7));
        hdr[5] = 2; // big-endian
        hdr[18] = 0x00;
        hdr[19] = 0xb7;
        assert_eq!(elf_machine(&hdr), Some(0xb7));
        assert_eq!(elf_machine(b"MZ\x90\x00 not elf at all"), None);
        assert_eq!(elf_machine(b"\x7fELF"), None);
    }

    #[test]
    fn the_arch_cross_check_covers_the_targets_we_ship_and_skips_darwin() {
        assert_eq!(expected_elf_machine(HOST), Some(0x3e));
        assert_eq!(expected_elf_machine(OTHER), Some(0xb7));
        assert_eq!(expected_elf_machine("aarch64-apple-darwin"), None);
    }

    /// The half of `fetch` that makes decisions, against archives a test can
    /// actually build. What a release asset is allowed to contain is a security
    /// boundary — the bytes come off the network and end up executed on someone
    /// else's server — so the refusals are pinned rather than assumed.
    #[test]
    fn a_release_archive_yields_a_server_or_is_refused() {
        let root = std::env::temp_dir().join(format!("cm-unpack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // An ELF header for OTHER, which is what a real asset would carry.
        let mut server = vec![0u8; 4096];
        server[..4].copy_from_slice(b"\x7fELF");
        server[5] = 1;
        server[18] = 0xb7;

        let tar_up = |name: &str, build: &dyn Fn(&Path)| -> PathBuf {
            let stage = root.join(name).join("stage");
            std::fs::create_dir_all(&stage).unwrap();
            build(&stage);
            let tgz = root.join(name).join("asset.tar.gz");
            let ok = Command::new("tar")
                .args(["-C", &stage.display().to_string(), "-czf"])
                .arg(&tgz)
                .arg(SERVER_BIN)
                .status()
                .expect("tar is required to fetch a released server");
            assert!(ok.success(), "packing the {name} fixture");
            tgz
        };
        let out = |name: &str| {
            let d = root.join(name).join("out");
            std::fs::create_dir_all(&d).unwrap();
            d
        };

        // The happy path: a flat archive holding exactly the binary, which is
        // what the release workflow's `tar -C <dir> … miao-server` makes.
        let good = tar_up("good", &|stage| {
            std::fs::write(stage.join(SERVER_BIN), &server).unwrap()
        });
        let (bin, raw) = unpack_server(&good, &out("good"), OTHER, "u").unwrap();
        assert_eq!(raw, server);
        assert!(bin.is_file());

        // An asset for the wrong architecture. It would upload cleanly and then
        // fail to exec on the remote, which is a terrible place to find out.
        let msg = unpack_server(&good, &out("arch"), HOST, "u").unwrap_err();
        assert!(msg.contains("architecture"), "{msg}");

        // A symlink wearing the member's name. tar extracts it happily; reading
        // through it would pack a file from anywhere on the machine.
        #[cfg(unix)]
        {
            let evil = tar_up("evil", &|stage| {
                std::os::unix::fs::symlink("/etc/passwd", stage.join(SERVER_BIN)).unwrap()
            });
            let msg = unpack_server(&evil, &out("evil"), OTHER, "u").unwrap_err();
            assert!(msg.contains("regular file"), "{msg}");
        }

        // An archive with no such member at all: tar fails, and the failure has
        // to surface rather than leaving an empty directory to read from.
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let tgz = empty.join("asset.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-C", &empty.display().to_string(), "-czf"])
                .arg(&tgz)
                .arg("--files-from")
                .arg("/dev/null")
                .status()
                .unwrap()
                .success()
        );
        assert!(unpack_server(&tgz, &out("empty"), OTHER, "u").is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Packing is the one memoised step, so its cache has to key on the binary's
    /// content — not on the archive merely existing.
    #[test]
    fn packing_is_reused_only_while_the_binary_is_unchanged() {
        let dir = std::env::temp_dir().join(format!("cm-server-pack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let raw = b"\x7fELF and then some payload bytes".repeat(64);
        let sha = hex(&Sha256::digest(&raw));
        let (path, len, repacked) = pack(&dir, "t", &raw, &sha).unwrap();
        assert!(repacked, "first pack must write");
        assert!(len > 0);

        let (_, _, again) = pack(&dir, "t", &raw, &sha).unwrap();
        assert!(!again, "an unchanged binary must reuse its archive");

        let other = b"a different server build entirely".repeat(64);
        let other_sha = hex(&Sha256::digest(&other));
        let (_, _, changed) = pack(&dir, "t", &other, &other_sha).unwrap();
        assert!(changed, "a new binary must be repacked");

        // A vanished archive must not be trusted just because the stamp agrees.
        std::fs::remove_file(&path).unwrap();
        let (_, _, refilled) = pack(&dir, "t", &other, &other_sha).unwrap();
        assert!(refilled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What [`pack`] writes must be readable by the decoder the **dashboard**
    /// ships, which is a different implementation by a different author.
    ///
    /// This is the only place in the tree where both codecs exist, so it is the
    /// only place the pairing can be checked at all. The realistic way to break
    /// it is not a bug but an improvement: adding the BCJ/x86 filter, which
    /// liblzma applies happily and would cut an executable by several percent,
    /// and which `lzma-rs` — LZMA2 only — cannot read. That ships a dashboard
    /// whose payload fails to unpack on first deploy, having passed every other
    /// test, so this asserts on the bytes rather than on the settings.
    #[test]
    fn what_pack_writes_is_readable_by_the_decoder_the_dashboard_ships() {
        let dir = std::env::temp_dir().join(format!("cm-server-xz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Repetitive enough to compress, so a silently-stored stream would show
        // up as a size failure rather than passing the round-trip regardless.
        let raw = b"\x7fELF and then some payload bytes".repeat(4096);
        let sha = hex(&Sha256::digest(&raw));
        let (path, len, _) = pack(&dir, "t", &raw, &sha).unwrap();

        let packed = std::fs::read(&path).unwrap();
        assert_eq!(packed.len() as u64, len);
        assert_eq!(&packed[..6], b"\xfd7zXZ\x00", "not an xz stream");
        assert!(
            packed.len() < raw.len() / 4,
            "{} bytes from {} — the stream is not actually compressed",
            packed.len(),
            raw.len()
        );

        let mut out = Vec::new();
        lzma_rs::xz_decompress(&mut &packed[..], &mut out)
            .expect("the shipped pure-Rust decoder must read what liblzma wrote");
        assert_eq!(out, raw);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
