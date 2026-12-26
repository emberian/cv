//! Logical session identity shared by discovery, search and custody.
use crate::{Harness, SessionRef};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub producer: String,
    pub profile: PathBuf,
    pub harness: Harness,
    pub native_id: String,
}

fn is_profile_sessions_dir(harness: Harness, p: &Path) -> bool {
    match harness {
        Harness::Claude => p.ends_with("projects"),
        Harness::Codex => p.ends_with("sessions") || p.ends_with("archived_sessions"),
        Harness::Gemini
        | Harness::Kimi
        | Harness::KimiCode
        | Harness::Qwen
        | Harness::Grok
        | Harness::Hermes
        | Harness::OpenClaw
        | Harness::Cursor
        | Harness::Antigravity
        | Harness::LmStudio
        | Harness::OpenCode
        | Harness::Cline
        | Harness::Roo
        | Harness::Continue
        | Harness::Goose
        | Harness::Zed
        | Harness::Devin
        | Harness::Pi
        | Harness::ChatGptExport
        | Harness::ClaudeExport
        | Harness::OpenSession => false,
    }
}

fn uses_subagents_dir(harness: Harness) -> bool {
    match harness {
        Harness::Claude => true,
        Harness::Codex
        | Harness::Gemini
        | Harness::Kimi
        | Harness::KimiCode
        | Harness::Qwen
        | Harness::Grok
        | Harness::Hermes
        | Harness::OpenClaw
        | Harness::Cursor
        | Harness::Antigravity
        | Harness::LmStudio
        | Harness::OpenCode
        | Harness::Cline
        | Harness::Roo
        | Harness::Continue
        | Harness::Goose
        | Harness::Zed
        | Harness::Devin
        | Harness::Pi
        | Harness::ChatGptExport
        | Harness::ClaudeExport
        | Harness::OpenSession => false,
    }
}

impl SessionKey {
    pub fn local(r: &SessionRef) -> Self {
        let root = r.path.ancestors().find(|p| is_profile_sessions_dir(r.harness, p));
        Self {
            producer: "local".into(),
            profile: root
                .and_then(Path::parent)
                .or_else(|| {
                    r.path
                        .ancestors()
                        .find(|p| uses_subagents_dir(r.harness) && p.ends_with("subagents"))
                        .and_then(|p| p.parent()?.parent())
                })
                .or_else(|| r.path.parent())
                .unwrap_or(&r.path)
                .to_owned(),
            harness: r.harness,
            native_id: r.id.clone(),
        }
    }

    /// A CLI selector and exact index term. Length framing keeps arbitrary component bytes distinct.
    pub fn selector(&self) -> String {
        let mut hash = blake3::Hasher::new();
        for part in [
            self.producer.as_bytes(),
            self.profile.as_os_str().as_encoded_bytes(),
            self.harness.as_str().as_bytes(),
        ] {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        format!("{}@{}", self.native_id, hash.finalize().to_hex())
    }

    pub fn split_selector(s: &str) -> Option<(&str, &str)> {
        let (id, suffix) = s.rsplit_once('@')?;
        (suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit())).then_some((id, suffix))
    }
}

/// The default and active homes of a harness whose profile is a home directory.
fn homes(harness: Harness) -> Vec<PathBuf> {
    let (active, default) = match harness {
        Harness::Claude => (crate::harness::claude::active_profile(), ".claude"),
        Harness::Codex => (
            crate::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            ".codex",
        ),
        Harness::Gemini
        | Harness::Kimi
        | Harness::KimiCode
        | Harness::Qwen
        | Harness::Grok
        | Harness::Hermes
        | Harness::OpenClaw
        | Harness::Cursor
        | Harness::Antigravity
        | Harness::LmStudio
        | Harness::OpenCode
        | Harness::Cline
        | Harness::Roo
        | Harness::Continue
        | Harness::Goose
        | Harness::Zed
        | Harness::Devin
        | Harness::Pi
        | Harness::ChatGptExport
        | Harness::ClaudeExport
        | Harness::OpenSession => return Vec::new(),
    };
    let default = crate::env::home_dir().map(|h| h.join(default));
    active.into_iter().chain(default).collect()
}

impl SessionRef {
    /// Accept a selector saved under another spelling of this same file. Discovery spells a
    /// path from the caller's environment (a linked or hard-linked home), while the index keeps
    /// the spelling it read. The spellings tried are the path's real location and the same place
    /// under the active and default homes, and each must be this very file. Never match a
    /// different copy by native id alone.
    pub fn matches_selector(&self, id: &str) -> bool {
        if self.session_selector() == id {
            return true;
        }
        if SessionKey::split_selector(id).is_none_or(|(n, _)| n != self.id) {
            return false;
        }
        let mut key = SessionKey::local(self);
        let Ok(within) = self.path.strip_prefix(&key.profile) else {
            return false;
        };
        // Try the known spellings before walking every component with realpath. If the
        // requested home is known, its file at this relative path must be the same one.
        for home in homes(self.harness) {
            key.profile = home;
            if key.selector() == id {
                return crate::source::same_file(&self.path, &key.profile.join(within));
            }
        }
        // A projects link can point *inside* another projects tree. The real path then
        // inherits that profile's hash but does not name its same-id transcript.
        self.path.canonicalize().is_ok_and(|path| {
            let spelled = SessionRef::new(self.id.clone(), self.harness, path);
            let real = SessionKey::local(&spelled);
            spelled.path.strip_prefix(&real.profile).ok() == Some(within) && real.selector() == id
        })
    }

    pub fn session_selector(&self) -> String {
        if self.path.to_string_lossy().ends_with(".pack.zst") && SessionKey::split_selector(&self.id).is_some() {
            return self.id.clone();
        }
        SessionKey::local(self).selector()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_saved_selector_matches_the_same_file_under_another_spelling_never_a_copy() {
        let world = crate::test_world("linked-selector");
        let default = world.home.join(".codex");
        let within = "sessions/rollout-one.jsonl";
        let session = |home: &Path| SessionRef::new("one", Harness::Codex, home.join(within));
        let saved = |home: &Path| session(home).session_selector();
        std::fs::create_dir_all(default.join("sessions")).unwrap();
        std::fs::write(default.join(within), "{}\n").unwrap();

        let linked = world.base.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        symlink(default.join("sessions"), linked.join("sessions")).unwrap();
        let hard = world.base.join("hard");
        std::fs::create_dir_all(hard.join("sessions")).unwrap();
        std::fs::hard_link(default.join(within), hard.join(within)).unwrap();
        let copy = world.base.join("copy");
        std::fs::create_dir_all(copy.join("sessions")).unwrap();
        std::fs::copy(default.join(within), copy.join(within)).unwrap();

        // The real location and the default home need nothing from the environment.
        assert!(session(&linked).matches_selector(&saved(&default)));
        assert!(session(&hard).matches_selector(&saved(&default)));
        // The active home is the other direction's witness.
        assert!(!session(&default).matches_selector(&saved(&linked)));
        for home in [&linked, &hard] {
            world.scope.set("CODEX_HOME", home);
            assert!(session(&default).matches_selector(&saved(home)), "{home:?}");
        }
        // Another file with the same id is another conversation, from either side.
        world.scope.set("CODEX_HOME", &copy);
        assert!(!session(&copy).matches_selector(&saved(&default)));
        assert!(!session(&default).matches_selector(&saved(&copy)));
        let other_id = SessionRef::new("two", Harness::Codex, linked.join(within));
        assert!(!other_id.matches_selector(&saved(&default)));
    }
}
