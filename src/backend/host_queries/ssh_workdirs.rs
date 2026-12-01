//! Picker filesystem queries over the host's shared SSH connection.
use crate::backend::tower_remote::TowerLink;
use crate::backend::{REMOTE_OUTPUT_CAP, capped_output_bytes, host_text_safe, login_shell_safe};
use anyhow::{Context, Result, bail, ensure};
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command};

const SCRIPT: &str = include_str!("workdirs.sh");
const DEADLINE: Duration = Duration::from_secs(15);
const MAX_MATCHES: usize = 4096;

pub(super) async fn complete(host: &TowerLink, prefix: &str) -> Result<Vec<String>> {
    completions(&query(host, "complete", prefix).await?)
}

pub(super) async fn check(host: &TowerLink, path: &str) -> Result<bool> {
    match query(host, "check", path).await?.as_slice() {
        b"yes" => Ok(true),
        b"no" => Ok(false),
        _ => bail!("Invalid directory check reply from SSH host"),
    }
}

fn command_line(operation: &str) -> String {
    // ssh hands this to the account's login shell. Only the fixed command and
    // operation cross that parser. POSIX read consumes the path as data, and
    // the second sh receives it as one argument and reads the program on stdin.
    format!(
        "{} {operation}",
        login_shell_safe(r#"IFS= read -r dir && exec /bin/sh -s -- "$0" "$dir""#)
    )
}

async fn query(host: &TowerLink, operation: &str, path: &str) -> Result<Vec<u8>> {
    ensure!(
        path.len() <= 4096 && !path.chars().any(char::is_control),
        "Invalid directory path"
    );
    tokio::time::timeout(DEADLINE, async {
        let command = host.picker_shell_command(command_line(operation)).await?;
        run(command, path).await
    })
    .await
    .context("SSH directory query timed out")?
}

async fn run(mut command: Command, path: &str) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start SSH directory query")?;
    let mut stdin = child.stdin.take().context("Missing SSH stdin")?;
    let input = async move {
        stdin.write_all(path.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.write_all(SCRIPT.as_bytes()).await
    };
    let (sent, output) = tokio::join!(input, capped_output_bytes(child, REMOTE_OUTPUT_CAP + 1));
    let (status, stdout, stderr) = output?;
    // A truncated set could make an ambiguous prefix look unique.
    ensure!(
        stdout.len() as u64 <= REMOTE_OUTPUT_CAP,
        "Too many directory matches. Type a longer prefix"
    );
    if !status.success() {
        let diagnostic = host_text_safe(&String::from_utf8_lossy(&stderr));
        bail!(
            "SSH directory query failed ({status}): {}",
            diagnostic.trim()
        );
    }
    sent.context("Could not send SSH directory query")?;
    Ok(stdout)
}

fn completions(stdout: &[u8]) -> Result<Vec<String>> {
    let entries = stdout
        .strip_prefix(b"dirs\0")
        .context("Invalid directory completion reply from SSH host")?;
    let mut matches = Vec::new();
    for field in entries.split_inclusive(|&b| b == 0) {
        let raw = field
            .strip_suffix(b"\0")
            .context("Incomplete directory completion reply from SSH host")?;
        let Ok(path) = std::str::from_utf8(raw) else {
            continue;
        };
        if path.chars().any(char::is_control) {
            continue;
        }
        ensure!(
            path.ends_with('/') && (path.starts_with("~/") || path.starts_with('/')),
            "Invalid directory match from SSH host"
        );
        ensure!(
            matches.len() < MAX_MATCHES,
            "Too many directory matches. Type a longer prefix"
        );
        matches.push(path.to_owned());
    }
    matches.sort_unstable();
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, path::Path};

    async fn shell(home: &Path, operation: &str, input: &str) -> Vec<u8> {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &command_line(operation)])
            .env("HOME", home);
        run(command, input).await.unwrap()
    }

    #[tokio::test]
    async fn picker_queries_the_remote_home_and_passes_names_as_data() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let physical_home = root.path().canonicalize().unwrap().join("account");
        fs::create_dir(&physical_home).unwrap();
        symlink(&physical_home, &home).unwrap();
        let outside = root.path().join("outside");
        let quoted = r#"white space '$($x)\[*?]"#;
        fs::create_dir_all(home.join(quoted)).unwrap();
        fs::create_dir_all(outside.join("target")).unwrap();
        symlink(outside.join("target"), home.join("link")).unwrap();
        symlink(home.join("missing"), home.join("broken")).unwrap();
        fs::write(home.join("file"), []).unwrap();
        fs::create_dir(home.join(".system config")).unwrap();
        fs::create_dir(home.join("bad\nname")).unwrap();

        for (input, expected) in [
            ("~".to_owned(), vec!["~/".to_owned()]),
            ("~/.sys".into(), vec!["~/.system config/".into()]),
            ("~/.".into(), vec!["~/.system config/".into()]),
            (
                home.join(".sys").display().to_string(),
                vec!["~/.system config/".into()],
            ),
            (
                physical_home.join(".sys").display().to_string(),
                vec!["~/.system config/".into()],
            ),
            ("".into(), vec!["~/link/".into(), format!("~/{quoted}/")]),
            (quoted.to_owned(), vec![format!("~/{quoted}/")]),
            ("link/../.sys".into(), vec!["~/.system config/".into()]),
            (
                outside.join("ta").display().to_string(),
                vec![format!("{}/target/", outside.display())],
            ),
            (
                format!("~/{}/ta", outside.display()),
                vec![format!("{}/target/", outside.display())],
            ),
            ("missing/".into(), Vec::new()),
        ] {
            assert_eq!(
                completions(&shell(&home, "complete", &input).await).unwrap(),
                expected,
                "{input}"
            );
        }
        for path in ["~", quoted, "link", "link/../.system config"] {
            assert_eq!(shell(&home, "check", path).await, b"yes", "{path}");
        }
        for path in ["", "missing", "broken", "file"] {
            assert_eq!(shell(&home, "check", path).await, b"no", "{path}");
        }
        let absolute_from_home = format!("~/{}/target", outside.display());
        assert_eq!(shell(&home, "check", &absolute_from_home).await, b"yes");
        let outside_prefix = format!("{}/ta", outside.display());
        assert_eq!(
            completions(&shell(Path::new("/"), "complete", &outside_prefix).await).unwrap(),
            [format!("~{}/target/", outside.display())]
        );
    }

    #[test]
    fn completions_skip_non_utf8_names_in_ssh_replies() {
        let reply = b"dirs\0~/first/\0~/invalid-\xff/\0~/last/\0";
        assert_eq!(completions(reply).unwrap(), ["~/first/", "~/last/"]);
    }

    #[test]
    fn incomplete_or_oversized_replies_cannot_create_a_false_unique_match() {
        for invalid in [b"banner\ndirs\0".as_slice(), b"dirs\0~/one/\0~/two/"] {
            assert!(completions(invalid).is_err());
        }
        let mut too_many = b"dirs\0".to_vec();
        for _ in 0..=MAX_MATCHES {
            too_many.extend_from_slice(b"~/x/\0");
        }
        assert!(completions(&too_many).is_err());
    }
}
