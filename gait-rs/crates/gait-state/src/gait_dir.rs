//! Locating the gait directory. Precedence: the `--gait-dir` flag, then
//! `$GAIT_DIR`, else an error. Nothing is searched for: the repo chooses no gait
//! dir. Shared by the CLI, the REPL, and the ACP adapter.
use std::path::{Path, PathBuf};

use gait_platform::{NativePlatform, Platform};

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.state.gait_dir")]
pub enum GaitDirError {
    #[error("no gait dir: pass --gait-dir <dir> or set GAIT_DIR")]
    #[coded(code = "not_set", class = Logical)]
    NotSet,
    #[error("gait dir {path} is inside the codebase {codebase}, which the agent can write. Move it out (`gait init --gait-dir ~/gait-home`) and name it with --gait-dir or GAIT_DIR, or pass --allow-intree.")]
    #[coded(code = "agent_writable", class = Logical)]
    AgentWritable { path: String, codebase: String },
}

/// `gait_dir` against the working directory, as the sandbox deny list must hold
/// it: a relative entry never matches.
pub fn absolute(gait_dir: &Path) -> PathBuf {
    let dir = if gait_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        gait_dir
    };
    // Fails only when the working directory is gone, and then so does any access.
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// The explicit gait dir: the `--gait-dir` flag, else `$GAIT_DIR`. An empty
/// value in either counts as absent. `None` when neither is set.
pub fn from_flag_or_env(flag: Option<PathBuf>) -> Option<PathBuf> {
    from_flag_or_env_with(&NativePlatform, flag)
}

pub fn from_flag_or_env_with(platform: &dyn Platform, flag: Option<PathBuf>) -> Option<PathBuf> {
    flag.filter(|dir| !dir.as_os_str().is_empty())
        .or_else(|| {
            platform
                .env("GAIT_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .map(|dir| absolute(&dir))
}

pub fn resolve(flag: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    resolve_with(&NativePlatform, flag)
}

pub fn resolve_with(platform: &dyn Platform, flag: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    from_flag_or_env_with(platform, flag)
        .ok_or_else(|| coded_error::into_anyhow(GaitDirError::NotSet))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gait_platform::PlatformKind;
    use std::ffi::OsString;

    struct FakePlatform {
        home: Option<PathBuf>,
        gait_dir: Option<OsString>,
    }

    impl Platform for FakePlatform {
        fn kind(&self) -> PlatformKind {
            PlatformKind::MacOs
        }

        fn home_dir(&self) -> Option<PathBuf> {
            self.home.clone()
        }

        fn config_dir(&self) -> Option<PathBuf> {
            None
        }

        fn data_dir(&self) -> Option<PathBuf> {
            None
        }

        fn cache_dir(&self) -> Option<PathBuf> {
            None
        }

        fn env(&self, name: &str) -> Option<OsString> {
            (name == "GAIT_DIR")
                .then(|| self.gait_dir.clone())
                .flatten()
        }
    }

    #[test]
    fn gait_dir_error_codes_are_unique() {
        coded_error::check_codes("gait.state.gait_dir.", &[GaitDirError::ALL_CODES]).unwrap();
    }

    #[test]
    fn a_relative_gait_dir_resolves_to_an_absolute_one() {
        let cwd = std::env::current_dir().unwrap();
        let flag = resolve(Some(PathBuf::from("relative-gait"))).unwrap();
        assert_eq!(flag, cwd.join("relative-gait"));
    }

    #[test]
    fn explicit_wins() {
        let p = PathBuf::from("/x/explicit");

        assert_eq!(resolve(Some(p.clone())).unwrap(), p);
    }

    #[test]
    fn resolve_with_no_flag_and_no_env_is_not_set() {
        let platform = FakePlatform {
            home: None,
            gait_dir: None,
        };
        let err = resolve_with(&platform, None).unwrap_err();
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.state.gait_dir.not_set"
        );
    }
}
