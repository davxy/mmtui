use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::vec::Vec;
use xdg::BaseDirectories;

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub fstype_ignore: Vec<String>,
    pub path_ignore: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fstype_ignore: [
                "tmpfs",
                "ramfs",
                "swap",
                "devtmpfs",
                "devpts",
                "hugetlbfs",
                "mqueue",
                "fuse.portal",
                "fuse.gvfsd-fuse",
            ]
            .map(String::from)
            .to_vec(),
            path_ignore: ["/tmp", "/sys", "/proc"].map(String::from).to_vec(),
        }
    }
}

impl Config {
    pub fn load_or_default() -> Self {
        Self::load().unwrap_or_default()
    }

    pub fn ignores_fstype(&self, fstype: &str) -> bool {
        self.fstype_ignore.iter().any(|ignore| ignore == fstype)
    }

    pub fn ignores_path(&self, path: &str) -> bool {
        self.path_ignore
            .iter()
            .any(|ignore| Path::new(path).starts_with(ignore))
    }

    fn load() -> Option<Self> {
        let basedirs = BaseDirectories::with_prefix("mmtui");
        let path = basedirs.find_config_file("mmtui.toml")?;

        eprintln!("Load config file from: {}", path.display());

        let data = match fs::read_to_string(&path) {
            Ok(data) => data,
            Err(err) => {
                eprintln!("Failed to read config file using default config:");
                eprintln!("{err}");
                return None;
            }
        };

        match toml::from_str(&data) {
            Ok(config) => Some(config),
            Err(err) => {
                eprintln!("Failed to parse config file using default config:");
                eprintln!("{err}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An ignored device is not in the table, so a path that only starts with the same text must not match.
    // The user cannot see why /tmpfiles is missing when the list has only /tmp.
    #[test]
    fn ignored_path_matches_itself_and_all_paths_below() {
        let config = Config {
            path_ignore: vec!["/tmp".to_owned(), "/mnt/a/".to_owned()],
            ..Config::default()
        };
        for path in ["/tmp", "/tmp/usb", "/mnt/a", "/mnt/a/b/c"] {
            assert!(config.ignores_path(path), "{path}");
        }
        for path in [
            "/tmpfiles",
            "/tmpfiles/usb",
            "/mnt/abc",
            "/mnt",
            "/",
            "/home/tmp",
        ] {
            assert!(!config.ignores_path(path), "{path}");
        }
    }

    // A user writes only the option to change. If the file then fails to load, all of
    // the user's options are lost. An omitted option must keep its built-in list.
    #[test]
    fn omitted_option_keeps_its_default() {
        let config: Config = toml::from_str(r#"path_ignore = ["/mnt/backup"]"#).unwrap();
        assert_eq!(config.path_ignore, ["/mnt/backup"]);
        assert_eq!(config.fstype_ignore, Config::default().fstype_ignore);
    }
}
