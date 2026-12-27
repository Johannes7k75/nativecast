//! Small persistent settings file (`key=value` lines).

use std::{collections::BTreeMap, fs, path::PathBuf};

pub struct Config {
    path: Option<PathBuf>,
    values: BTreeMap<String, String>,
}

fn config_path() -> Option<PathBuf> {
    // Lets two instances with separate identities run on one machine.
    if let Some(p) = std::env::var_os("NATIVECAST_CONFIG") {
        return Some(PathBuf::from(p));
    }
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    base.map(|b| b.join("nativecast").join("config"))
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        let text = path.as_ref().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
        Self { path, values: parse(&text) }
    }

    /// Settings that are never written to disk.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self { path: None, values: BTreeMap::new() }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn get_num(&self, key: &str) -> Option<u32> {
        self.get(key)?.parse().ok()
    }

    pub fn set(&mut self, key: &str, value: impl ToString) {
        let value = value.to_string().replace(['\n', '\r'], " ");
        if self.get(key) != Some(&value) {
            self.values.insert(key.to_owned(), value);
            self.save();
        }
    }

    /// Replaces all settings whose names start with `prefix`.
    pub fn replace(&mut self, prefix: &str, entries: impl IntoIterator<Item = (String, String)>) {
        self.values.retain(|k, _| !k.starts_with(prefix));
        self.values.extend(entries.into_iter().map(|(k, v)| (k, v.replace(['\n', '\r'], " "))));
        self.save();
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let text: String = self.values.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        // The file holds the private key that identifies this installation.
        #[cfg(unix)]
        {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path);
            if let Ok(mut f) = file {
                let _ = f.write_all(text.as_bytes());
            }
        }
        #[cfg(not(unix))]
        let _ = fs::write(path, text);
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect::<Option<_>>()?;
    digits.chunks(2).map(|pair| Some(pair[0] << 4 | pair.get(1)?)).collect()
}

fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_lines_and_ignores_garbage() {
        let v = super::parse("fps=60\nnonsense\n name = a=b \n");
        assert_eq!(v["fps"], "60");
        assert_eq!(v["name"], "a=b");
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn hex_survives_the_trip() {
        assert_eq!(super::from_hex(&super::to_hex(&[0, 0xa5, 0xff])), Some(vec![0, 0xa5, 0xff]));
        assert_eq!((super::from_hex("abc"), super::from_hex("xy"), super::from_hex("ää")), (None, None, None));
    }
}
