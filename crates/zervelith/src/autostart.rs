use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const ENTRY: &str = "autostart/zervelith.desktop";
const LEGACY_ENTRY: &str = "autostart/tuf-helper.desktop";
const GROUP: &str = "[Desktop Entry]";
const TEMPLATE: &str = "[Desktop Entry]\nType=Application\nName=Zervelith\nIcon=zervelith\nStartupWMClass=zervelith\nTerminal=false\nX-Zervelith-Managed=true\n";
// GIO resolves the first token before expanding percent field codes.
const SHELL_PREFIX: &str = r#"/bin/sh -c "exec \\"\\$0\\" \\"\\$@\\"" "#;

struct Autostart {
    user: PathBuf,
    legacy_user: Option<PathBuf>,
    system: Vec<PathBuf>,
    desktops: Vec<String>,
    bin_dirs: Vec<PathBuf>,
    install_dirs: Vec<PathBuf>,
}

impl Autostart {
    fn from_environment() -> io::Result<Self> {
        let absolute = |key| {
            env::var_os(key)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let home = absolute("HOME");
        let config = absolute("XDG_CONFIG_HOME")
            .or_else(|| home.as_ref().map(|path| path.join(".config")))
            .ok_or_else(|| {
                io::Error::other("Could not locate your desktop configuration directory")
            })?;
        let system = env::var_os("XDG_CONFIG_DIRS")
            .filter(|paths| !paths.is_empty())
            .unwrap_or_else(|| "/etc/xdg".into());
        let search_path = env::var_os("PATH").unwrap_or_default();
        let install_dirs = [
            absolute("XDG_BIN_HOME"),
            home.map(|path| path.join(".local/bin")),
            Some("/usr/local/bin".into()),
            Some("/usr/bin".into()),
        ];
        Ok(Self {
            user: config.join(ENTRY),
            legacy_user: Some(config.join(LEGACY_ENTRY)),
            system: env::split_paths(&system)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(ENTRY))
                .collect(),
            desktops: env::var("XDG_CURRENT_DESKTOP")
                .unwrap_or_default()
                .split(':')
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
            bin_dirs: env::split_paths(&search_path)
                .filter(|path| path.is_absolute())
                .collect(),
            install_dirs: install_dirs.into_iter().flatten().collect(),
        })
    }

    fn inherited(&self) -> io::Result<Option<String>> {
        for path in &self.system {
            if let Some(entry) = read_optional(path)? {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    fn legacy_managed_active(&self, entry: &str) -> bool {
        let value = |key| desktop_value(entry, key);
        desktop_value(entry, "X-TUF-Helper-Managed") == Some("true")
            && value("Type") == Some("Application")
            && value("Hidden") != Some("true")
            && value("X-GNOME-Autostart-enabled") != Some("false")
    }

    fn migrate_legacy_entry(&self) -> io::Result<bool> {
        let Some(legacy_path) = &self.legacy_user else {
            return Ok(false);
        };
        let Some(legacy) = read_optional(legacy_path)? else {
            return Ok(false);
        };
        if desktop_value(&legacy, "X-TUF-Helper-Managed") != Some("true") {
            return Ok(false);
        }
        let active = self.legacy_managed_active(&legacy);
        if active {
            if self.set_enabled(true).is_ok() {
                return Ok(true);
            }
            return Ok(false);
        }
        let _ = fs::remove_file(legacy_path);
        Ok(false)
    }

    fn cleanup_legacy_entry(&self) {
        let Some(legacy_path) = &self.legacy_user else {
            return;
        };
        if let Ok(Some(legacy)) = read_optional(legacy_path) {
            if desktop_value(&legacy, "X-TUF-Helper-Managed") == Some("true") {
                let _ = fs::remove_file(legacy_path);
            }
        }
    }

    fn enabled(&self) -> io::Result<bool> {
        if let Some(entry) = read_optional(&self.user)? {
            return Ok(self.entry_enabled(&entry));
        }
        if let Some(entry) = self.inherited()? {
            return Ok(self.entry_enabled(&entry));
        }
        self.migrate_legacy_entry()
    }

    fn entry_enabled(&self, entry: &str) -> bool {
        let value = |key| desktop_value(entry, key);
        let in_desktop = |list: &str| {
            list.split(';')
                .any(|name| self.desktops.iter().any(|desktop| desktop == name))
        };
        if value("Type") != Some("Application")
            || value("Hidden") == Some("true")
            || value("X-GNOME-Autostart-enabled") == Some("false")
            || value("OnlyShowIn").is_some_and(|list| !in_desktop(list))
            || value("NotShowIn").is_some_and(in_desktop)
        {
            return false;
        }
        let resolves = |program: &str| {
            let path = Path::new(program);
            if path.is_absolute() {
                return executable(path);
            }
            !program.is_empty()
                && !program.contains('/')
                && self.bin_dirs.iter().any(|dir| executable(&dir.join(path)))
        };
        if let Some(try_exec) = value("TryExec").filter(|program| !program.is_empty()) {
            if !unescape_value(try_exec).is_some_and(|program| resolves(&program)) {
                return false;
            }
        }
        value("Exec")
            .and_then(|command| exec_program(command.strip_prefix(SHELL_PREFIX).unwrap_or(command)))
            .is_some_and(|program| resolves(&program))
    }

    fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        let user = read_optional(&self.user)?;
        let inherited = if user.is_none() || enabled {
            self.inherited()?
        } else {
            None
        };
        if user
            .as_deref()
            .or(inherited.as_deref())
            .is_some_and(|entry| self.entry_enabled(entry))
            == enabled
        {
            return Ok(());
        }
        if enabled
            && user.as_deref() == Some(&format!("{TEMPLATE}Hidden=true\n"))
            && inherited
                .as_deref()
                .is_some_and(|entry| self.entry_enabled(entry))
        {
            fs::remove_file(&self.user)?;
            self.cleanup_legacy_entry();
            return Ok(());
        }

        let mut entry = user.unwrap_or_else(|| TEMPLATE.into());
        if !entry.lines().any(|line| line.trim() == GROUP) {
            return Err(io::Error::other("The existing login entry is malformed"));
        }
        if enabled {
            let exec = self
                .install_dirs
                .iter()
                .chain(&self.bin_dirs)
                .map(|dir| dir.join("zervelith"))
                .find(|path| {
                    executable(path)
                        && path.canonicalize().is_ok_and(|actual| {
                            !actual.ancestors().any(|dir| {
                                dir.file_name()
                                    .is_some_and(|name| name == "debug" || name == "release")
                                    && dir
                                        .parent()
                                        .and_then(Path::file_name)
                                        .is_some_and(|name| name == "target")
                            })
                        })
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Install Zervelith before enabling launch at login",
                    )
                })?;
            let quoted = desktop_exec(&exec)?;
            let prefix = if exec.to_str().is_some_and(|path| path.contains(['%', '='])) {
                SHELL_PREFIX
            } else {
                ""
            };
            update_value(&mut entry, "Exec", &format!("{prefix}{quoted} --minimized"));
            if desktop_value(&entry, "TryExec").is_some()
                && desktop_value(&entry, "X-Zervelith-Managed") == Some("true")
            {
                let try_exec = exec
                    .to_str()
                    .expect("desktop_exec validated UTF-8")
                    .replace('\\', "\\\\");
                update_value(&mut entry, "TryExec", &try_exec);
            }
            if desktop_value(&entry, "X-GNOME-Autostart-enabled").is_some() {
                update_value(&mut entry, "X-GNOME-Autostart-enabled", "true");
            }
        }
        update_value(&mut entry, "Hidden", if enabled { "false" } else { "true" });
        let parent = self.user.parent().expect("autostart entry has a parent");
        fs::create_dir_all(parent)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(entry.as_bytes())?;
        staged.as_file().sync_all()?;
        staged.persist(&self.user)?;
        self.cleanup_legacy_entry();
        Ok(())
    }
}

fn executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn desktop_value<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    entry
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != GROUP)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, value)| (name.trim() == key).then(|| value.trim()))
}

fn update_value(entry: &mut String, key: &str, value: &str) {
    let mut in_desktop_group = false;
    let mut inserted = false;
    let mut updated = String::new();
    for line in entry.lines() {
        let normalized = line.trim();
        if normalized.starts_with('[') {
            if in_desktop_group && !inserted {
                let _ = writeln!(updated, "{key}={value}");
                inserted = true;
            }
            in_desktop_group = normalized == GROUP;
        }
        if in_desktop_group
            && normalized
                .split_once('=')
                .is_some_and(|(name, _)| name.trim() == key)
        {
            if !inserted {
                let _ = writeln!(updated, "{key}={value}");
                inserted = true;
            }
        } else {
            let _ = writeln!(updated, "{line}");
        }
    }
    if !inserted {
        let _ = writeln!(updated, "{key}={value}");
    }
    *entry = updated;
}

fn unescape_value(value: &str) -> Option<String> {
    let mut chars = value.chars();
    let mut decoded = String::new();
    while let Some(ch) = chars.next() {
        decoded.push(if ch == '\\' {
            match chars.next()? {
                's' => ' ',
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                '\\' => '\\',
                _ => return None,
            }
        } else {
            ch
        });
    }
    Some(decoded)
}

fn exec_program(value: &str) -> Option<String> {
    let decoded = unescape_value(value)?;
    let mut chars = decoded.chars().peekable();
    let quoted = chars.next_if_eq(&'"').is_some();
    let mut program = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted => {
                return chars
                    .peek()
                    .is_none_or(|ch| ch.is_whitespace())
                    .then_some(program)
            }
            ch if ch.is_whitespace() && !quoted => return Some(program),
            '\\' if quoted => program.push(chars.next()?),
            '%' => {
                chars.next_if_eq(&'%')?;
                program.push('%');
            }
            _ => program.push(ch),
        }
    }
    (!quoted).then_some(program)
}

pub fn enabled() -> io::Result<bool> {
    Autostart::from_environment()?.enabled()
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    Autostart::from_environment()?.set_enabled(enabled)
}

fn desktop_exec(path: &Path) -> io::Result<String> {
    let path = path
        .to_str()
        .filter(|p| !p.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("The executable path cannot be used in a desktop entry"))?;
    let mut command = String::from("\"");
    for ch in path.chars() {
        match ch {
            '\\' => command.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                command.push_str("\\\\");
                command.push(ch);
            }
            '%' => command.push_str("%%"),
            _ => command.push(ch),
        }
    }
    command.push('"');
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_quotes_paths_and_field_codes() {
        assert_eq!(
            desktop_exec(Path::new("/tmp/a b%/zervelith")).unwrap(),
            "\"/tmp/a b%%/zervelith\""
        );
        assert!(desktop_exec(Path::new("/tmp/bad\nname")).is_err());
    }

    #[test]
    fn inherited_login_entry_obeys_desktop_and_user_override() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("custom bin%").join("zervelith");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let user = tmp.path().join("config/autostart/zervelith.desktop");
        let system = tmp.path().join("etc/autostart/zervelith.desktop");
        fs::create_dir_all(system.parent().unwrap()).unwrap();
        let command = desktop_exec(&bin).unwrap();
        fs::write(
            &system,
            format!("[Desktop Entry]\nType=Application\nName=Zervelith\nExec={command} --minimized\nOnlyShowIn=GNOME;\n"),
        )
        .unwrap();
        let config = Autostart {
            user: user.clone(),
            legacy_user: None,
            system: vec![system.clone()],
            desktops: vec!["KDE".into()],
            bin_dirs: vec![bin.parent().unwrap().into()],
            install_dirs: vec![],
        };
        assert!(!config.enabled().unwrap());
        let config = Autostart {
            desktops: vec!["GNOME".into()],
            ..config
        };
        assert!(config.enabled().unwrap());
        config.set_enabled(false).unwrap();
        config.set_enabled(false).unwrap();
        assert!(!config.enabled().unwrap());
        assert!(fs::read_to_string(&user).unwrap().contains("Hidden=true"));
        assert!(system.is_file());
        config.set_enabled(true).unwrap();
        assert!(config.enabled().unwrap());
        fs::remove_file(bin).unwrap();
        assert!(!config.enabled().unwrap());
    }

    #[test]
    fn owned_login_entry_handles_literal_executable_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin=50% \"quoted\" \\ dollar$");
        fs::create_dir_all(&dir).unwrap();
        let program = dir.join("zervelith");
        fs::write(&program, "").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let config = Autostart {
            user: tmp.path().join("autostart/zervelith.desktop"),
            legacy_user: None,
            system: vec![],
            desktops: vec![],
            bin_dirs: vec![],
            install_dirs: vec![dir],
        };
        config.set_enabled(true).unwrap();
        assert!(config.enabled().unwrap());
        fs::remove_file(program).unwrap();
        assert!(!config.enabled().unwrap());
    }

    #[test]
    fn migrates_managed_legacy_autostart_entry_to_zervelith() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let program = bin_dir.join("zervelith");
        fs::write(&program, "").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();

        let autostart_dir = tmp.path().join("autostart");
        fs::create_dir_all(&autostart_dir).unwrap();
        let legacy = autostart_dir.join("tuf-helper.desktop");
        fs::write(
            &legacy,
            "[Desktop Entry]\nType=Application\nName=Zervelith\nExec=/usr/bin/tuf-gui --minimized\nHidden=false\nX-TUF-Helper-Managed=true\n",
        )
        .unwrap();

        let user = autostart_dir.join("zervelith.desktop");
        let config = Autostart {
            user: user.clone(),
            legacy_user: Some(legacy.clone()),
            system: vec![],
            desktops: vec![],
            bin_dirs: vec![],
            install_dirs: vec![bin_dir],
        };
        assert!(config.enabled().unwrap());
        assert!(user.is_file());
        assert!(!legacy.exists());
    }
}
