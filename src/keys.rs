//! SSH key discovery, generation and copy-ready setup instructions.

use crate::config::{self, Profile, ProfileKind};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SshKeyInfo {
    /// Private key path.
    pub path: PathBuf,
    pub public_path: PathBuf,
    pub name: String,
    pub public_key: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct GenerateKeyRequest {
    pub name: String,
    pub comment: String,
    pub passphrase: String,
}

pub fn ssh_dir() -> PathBuf {
    config::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh")
}

pub fn scan_keys() -> Vec<SshKeyInfo> {
    scan_keys_in(&ssh_dir())
}

pub fn scan_keys_in(dir: &Path) -> Vec<SshKeyInfo> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for entry in entries.flatten() {
        let public_path = entry.path();
        if public_path.extension().and_then(|ext| ext.to_str()) != Some("pub") {
            continue;
        }
        let private_path = public_path.with_extension("");
        if !private_path.is_file() {
            continue;
        }
        let name = private_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let public_key = fs::read_to_string(&public_path)
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        keys.push(SshKeyInfo {
            path: private_path,
            public_path,
            name,
            public_key,
        });
    }
    keys.sort_by(|left, right| left.name.cmp(&right.name));
    keys
}

pub fn read_private_key(key: &SshKeyInfo) -> Option<String> {
    fs::read_to_string(&key.path).ok()
}

pub fn validate_key_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Укажите имя файла ключа.".into());
    }
    if name == "." || name == ".." {
        return Err("Недопустимое имя ключа.".into());
    }
    if name.contains('/') || name.contains('\\') {
        return Err("Имя ключа не должно содержать путь: укажите только имя файла.".into());
    }
    if name.ends_with(".pub") {
        return Err("Имя ключа указывается без суффикса .pub.".into());
    }
    if name.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("Имя ключа не должно содержать пробелы и управляющие символы.".into());
    }
    if name.starts_with('-') || name.starts_with('.') {
        return Err("Имя ключа не должно начинаться с точки или дефиса.".into());
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err("В имени ключа допустимы только латинские буквы, цифры, точка, _ и -.".into());
    }
    if matches!(
        name,
        "config" | "known_hosts" | "known_hosts.old" | "authorized_keys" | "authorized_keys2"
    ) {
        return Err("Это служебное имя файла SSH, а не имя ключа.".into());
    }
    Ok(())
}

pub fn unique_key_name_in(dir: &Path, base: &str) -> String {
    let base = base.trim();
    let candidate = |name: &str| -> bool {
        !dir.join(name).exists() && !dir.join(format!("{name}.pub")).exists()
    };
    if candidate(base) {
        return base.to_owned();
    }
    for index in 1..10_000 {
        let candidate_name = if index == 1 {
            format!("{base}_blazar")
        } else {
            format!("{base}_blazar_{index}")
        };
        if candidate(&candidate_name) {
            return candidate_name;
        }
    }
    format!("{base}_blazar_{}", std::process::id())
}

fn keygen_with_pty(private_path: &Path, comment: &str, passphrase: &str) -> Result<(), String> {
    let mut cmd = CommandBuilder::new("ssh-keygen");
    for arg in ["-t", "ed25519", "-f"] {
        cmd.arg(arg);
    }
    cmd.arg(private_path);
    cmd.arg("-C");
    cmd.arg(comment);
    cmd.arg("-q");
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 160,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| format!("Не удалось открыть PTY для ssh-keygen: {err}"))?;
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|err| format!("Не удалось запустить ssh-keygen: {err}"))?;
    drop(pair.slave);
    let mut writer = pair
        .master
        .take_writer()
        .map_err(|err| format!("Не удалось открыть ввод ssh-keygen: {err}"))?;
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| format!("Не удалось открыть вывод ssh-keygen: {err}"))?;
    let (output_tx, output_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0u8; 4096];
        while let Ok(read) = reader.read(&mut buffer) {
            if read == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..read]);
        }
        let _ = output_tx.send(String::from_utf8_lossy(&output).into_owned());
    });
    let submit = |writer: &mut Box<dyn std::io::Write + Send>| -> Result<(), String> {
        writer
            .write_all(passphrase.as_bytes())
            .and_then(|_| writer.write_all(b"\r"))
            .and_then(|_| writer.flush())
            .map_err(|err| format!("Не удалось передать парольную фразу: {err}"))
    };
    thread::sleep(Duration::from_millis(150));
    submit(&mut writer)?;
    thread::sleep(Duration::from_millis(150));
    submit(&mut writer)?;
    let status = child
        .wait()
        .map_err(|err| format!("ssh-keygen завершился с ошибкой: {err}"))?;
    let details = output_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    if status.success() {
        Ok(())
    } else if details.trim().is_empty() {
        Err("ssh-keygen завершился с ошибкой.".into())
    } else {
        Err(format!("ssh-keygen: {}", details.trim()))
    }
}

pub fn generate_key(req: &GenerateKeyRequest) -> Result<SshKeyInfo, String> {
    generate_key_in(&ssh_dir(), req)
}

pub fn generate_key_in(dir: &Path, req: &GenerateKeyRequest) -> Result<SshKeyInfo, String> {
    validate_key_name(&req.name)?;
    let existed = dir.exists();
    fs::create_dir_all(dir)
        .map_err(|err| format!("Не удалось создать {}: {err}", dir.display()))?;
    let _ = existed;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }

    let name = req.name.trim();
    let private_path = dir.join(name);
    let public_path = dir.join(format!("{name}.pub"));
    if private_path.exists() || public_path.exists() {
        return Err(format!("Ключ {name} уже существует. Выберите другое имя."));
    }

    if req.passphrase.is_empty() {
        let output = Command::new("ssh-keygen")
            .arg("-t")
            .arg("ed25519")
            .arg("-f")
            .arg(&private_path)
            .arg("-N")
            .arg("")
            .arg("-C")
            .arg(&req.comment)
            .arg("-q")
            .output()
            .map_err(|err| format!("Не удалось запустить ssh-keygen: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let details = format!("{}{}", stdout.trim(), stderr.trim());
            return Err(if details.is_empty() {
                "ssh-keygen завершился с ошибкой.".into()
            } else {
                format!("ssh-keygen: {details}")
            });
        }
    } else {
        // Never pass the passphrase in argv: ssh-keygen reads it from the
        // terminal, so feed it through a private PTY instead.
        keygen_with_pty(&private_path, &req.comment, &req.passphrase)?;
    }
    if !private_path.is_file() || !public_path.is_file() {
        return Err("ssh-keygen не создал пару ключей.".into());
    }

    let public_key = fs::read_to_string(&public_path)
        .map_err(|err| format!("Не удалось прочитать публичный ключ: {err}"))?
        .trim()
        .to_owned();
    Ok(SshKeyInfo {
        path: private_path,
        public_path,
        name: name.to_owned(),
        public_key: Some(public_key),
    })
}

/// True when the profile's `identity` points at this key (accepts both `~/...`
/// and an absolute path).
pub fn profile_uses_key(profile: &Profile, key: &SshKeyInfo) -> bool {
    if profile.auth == crate::config::AuthMode::Password {
        return false;
    }
    let Some(identity) = profile
        .identity
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    else {
        return false;
    };
    config::expand_tilde(identity.trim()) == key.path || identity.trim() == short_path(&key.path)
}

fn shell_path(path: &Path) -> String {
    if let Some(home) = config::home_dir()
        && let Ok(relative) = path.strip_prefix(&home)
    {
        return format!("~/{}", shell_quote(&relative.display().to_string()));
    }
    shell_quote(&path.display().to_string())
}

/// Shell-quote a single argument for a POSIX shell / ssh command line.
pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "@%_+=:,./-".contains(ch))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Target argument for ssh / ssh-copy-id (`user@host` or just `host`).
pub fn ssh_target(profile: &Profile) -> String {
    match profile
        .user
        .as_deref()
        .filter(|user| !user.trim().is_empty())
    {
        Some(user) => format!("{}@{}", user.trim(), profile.host.trim()),
        None => profile.host.trim().to_owned(),
    }
}

/// A shell command that installs the key's public part on the host using
/// password authentication (ssh-copy-id asks for the password itself).
pub fn ssh_copy_id_command(profile: &Profile, key: &SshKeyInfo) -> Option<String> {
    if profile.kind != ProfileKind::Ssh || profile.host.trim().is_empty() {
        return None;
    }
    let mut parts = vec![
        "ssh-copy-id".to_owned(),
        "-i".to_owned(),
        shell_quote(&key.public_path.display().to_string()),
        "-o".to_owned(),
        "PubkeyAuthentication=no".to_owned(),
        "-o".to_owned(),
        "PreferredAuthentications=keyboard-interactive,password".to_owned(),
    ];
    if let Some(port) = profile.port {
        parts.push("-p".to_owned());
        parts.push(port.to_string());
    }
    // Keep ProxyJump / ProxyCommand / ConnectTimeout and other profile
    // options consistent with normal sessions.
    for arg in &profile.extra_args {
        parts.push(shell_quote(arg));
    }
    parts.push(shell_quote(&ssh_target(profile)));
    Some(parts.join(" "))
}

/// A path for display: `~/.ssh/...` when it lives under the user's home.
pub fn short_path(path: &Path) -> String {
    if let Some(home) = config::home_dir()
        && let Ok(relative) = path.strip_prefix(&home)
    {
        return format!("~/{}", relative.display());
    }
    path.display().to_string()
}

/// Copy-ready instructions for using a key. Only the public key is put on the
/// server; the private key stays local.
pub fn instructions(key: &SshKeyInfo, user: &str, host: &str, port: Option<u16>) -> String {
    let path = shell_path(&key.path);
    let public_path = shell_path(&key.public_path);
    let public_key = key
        .public_key
        .clone()
        .unwrap_or_else(|| "<публичный ключ>".into())
        .replace('\'', "'\\''");
    let host = if host.trim().is_empty() {
        "server".to_owned()
    } else {
        host.trim().to_owned()
    };
    let target = if user.trim().is_empty() {
        format!("user@{host}")
    } else {
        format!("{}@{host}", user.trim())
    };
    let target = shell_quote(&target);
    let port_flag = match port {
        Some(port) if port != 22 => format!("-p {port} "),
        _ => String::new(),
    };
    format!(
        "Локально:\n  chmod 600 {path}\n  eval \"$(ssh-agent -s)\"\n  ssh-add {path}\n\nНа сервере (нужен только публичный ключ, приватный не копируйте):\n  ssh-copy-id {port_flag}-i {public_path} {target}\n\nВручную на сервере:\n  mkdir -p ~/.ssh && chmod 700 ~/.ssh\n  echo '{public_key}' >> ~/.ssh/authorized_keys\n  chmod 600 ~/.ssh/authorized_keys\n\nПроверка:\n  ssh {port_flag}-i {path} {target}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(tag: &str) -> PathBuf {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp");
        let _ = fs::create_dir_all(&base);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_key_names() {
        assert!(validate_key_name("id_ed25519").is_ok());
        assert!(validate_key_name("id_ed25519.pub").is_err());
        assert!(validate_key_name("../evil").is_err());
        assert!(validate_key_name("with space").is_err());
        assert!(validate_key_name("").is_err());
    }

    #[test]
    fn scans_existing_key_pairs() {
        let dir = unique_dir("keys");
        fs::write(dir.join("id_test"), "PRIVATE").unwrap();
        fs::write(dir.join("id_test.pub"), "ssh-ed25519 AAAA test\n").unwrap();
        fs::write(dir.join("only.pub"), "ssh-ed25519 BBBB\n").unwrap();

        let keys = scan_keys_in(&dir);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].name, "id_test");
        assert_eq!(keys[0].public_key.as_deref(), Some("ssh-ed25519 AAAA test"));
    }

    #[test]
    fn picks_unique_name() {
        let dir = unique_dir("names");
        fs::write(dir.join("id_ed25519"), "x").unwrap();
        assert_eq!(unique_key_name_in(&dir, "id_ed25519"), "id_ed25519_blazar");
        assert_eq!(unique_key_name_in(&dir, "fresh"), "fresh");
    }

    #[test]
    fn instructions_use_public_key_and_port() {
        let key = SshKeyInfo {
            path: PathBuf::from("/home/user/.ssh/id_ed25519"),
            public_path: PathBuf::from("/home/user/.ssh/id_ed25519.pub"),
            name: "id_ed25519".into(),
            public_key: Some("ssh-ed25519 AAAA test".into()),
        };
        let text = instructions(&key, "root", "prod", Some(2222));
        assert!(text.contains("ssh-copy-id -p 2222 -i"));
        assert!(text.contains("echo 'ssh-ed25519 AAAA test'"));
        assert!(text.contains("ssh -p 2222 -i"));
    }

    #[test]
    fn generates_key_with_passphrase_without_argv() {
        if Command::new("ssh-keygen").arg("-V").output().is_err() {
            return;
        }
        let dir = unique_dir("generate-pass");
        let key = generate_key_in(
            &dir,
            &GenerateKeyRequest {
                name: "id_pass".into(),
                comment: "blazar test".into(),
                passphrase: "correct horse".into(),
            },
        )
        .expect("key with passphrase must be generated");
        assert!(key.path.is_file());
        assert!(key.public_path.is_file());
        let unlocked = Command::new("ssh-keygen")
            .args(["-y", "-P", "correct horse", "-f"])
            .arg(&key.path)
            .output()
            .unwrap();
        assert!(unlocked.status.success(), "passphrase must unlock the key");
        let locked = Command::new("ssh-keygen")
            .args(["-y", "-P", "wrong passphrase", "-f"])
            .arg(&key.path)
            .output()
            .unwrap();
        assert!(
            !locked.status.success(),
            "wrong passphrase must not unlock the key"
        );
    }

    #[test]
    fn generates_ed25519_key_when_ssh_keygen_exists() {
        if Command::new("ssh-keygen").arg("-V").output().is_err() {
            return;
        }
        let dir = unique_dir("generate");
        let key = generate_key_in(
            &dir,
            &GenerateKeyRequest {
                name: "id_test".into(),
                comment: "blazar test".into(),
                passphrase: String::new(),
            },
        )
        .expect("key must be generated");
        assert!(key.path.is_file());
        assert!(key.public_path.is_file());
        assert!(key.public_key.unwrap().contains("ssh-ed25519"));
        assert!(
            generate_key_in(
                &dir,
                &GenerateKeyRequest {
                    name: "id_test".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    use crate::config::{AuthMode, ProfileKind};

    #[test]
    fn shell_quote_handles_apostrophe() {
        assert_eq!(shell_quote("plain-value"), "plain-value");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn maps_key_to_profile_and_builds_deploy_command() {
        let key = SshKeyInfo {
            path: ssh_dir().join("id_test"),
            public_path: ssh_dir().join("id_test.pub"),
            name: "id_test".into(),
            public_key: Some("ssh-ed25519 AAAA test".into()),
        };
        let mut profile = Profile {
            name: "prod".into(),
            kind: ProfileKind::Ssh,
            host: "prod".into(),
            user: Some("root".into()),
            port: Some(2222),
            auth: AuthMode::Key,
            identity: Some("~/.ssh/id_test".into()),
            ..Default::default()
        };
        assert!(profile_uses_key(&profile, &key));
        let command = ssh_copy_id_command(&profile, &key).unwrap();
        assert!(command.starts_with("ssh-copy-id -i "));
        assert!(command.contains("-p 2222"));
        assert!(command.contains("root@prod"));
        assert!(command.contains("PubkeyAuthentication=no"));
        profile.identity = Some("~/.ssh/other".into());
        assert!(!profile_uses_key(&profile, &key));
    }
}
