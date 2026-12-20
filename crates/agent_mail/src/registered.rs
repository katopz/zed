//! Named workspace agents (issue 146 F3): `agent-mail register <name>` gives
//! a live session a stable inbox name (`zed@amo`) on top of the one its
//! harness assigned. A registration is a claim, not a registry of its own:
//! the session's hook reads its registered names alongside its aliases, and
//! the claim lapses with the session's process, so a later session may take
//! the name over. Rename history stays in `aliases/`, untouched.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{ALL_NAME, ANY_NAME, BOSS_INBOX, Mailroom, process_alive, validate_name};

/// Inboxes with a fleet-wide meaning that no session may claim.
const RESERVED: [&str; 4] = [ANY_NAME, ALL_NAME, BOSS_INBOX, "orchestrator"];

/// Receipt reason for mail sent to a registered name whose session is gone:
/// it waits in the inbox for whoever registers the name next.
pub const REGISTERED_OWNER_NOT_LIVE: &str = "registered-owner-not-live";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub name: String,
    pub session_id: String,
    /// The session's own mail name when it registered.
    pub owner: String,
    pub pid: u32,
}

impl Registration {
    pub fn is_live(&self) -> bool {
        process_alive(self.pid)
    }
}

impl Mailroom {
    fn registered_dir(&self) -> PathBuf {
        self.home().join("registered")
    }

    pub fn registration(&self, name: &str) -> Option<Registration> {
        let name = validate_name(name).ok()?;
        let bytes = fs::read(self.registered_dir().join(format!("{name}.json"))).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Claims `registration.name` for its session. A live session holding
    /// the name refuses the claim; a dead one's claim is taken over.
    pub fn register(&self, registration: &Registration) -> Result<()> {
        let name = validate_name(&registration.name)?;
        validate_name(&registration.session_id)?;
        if RESERVED.contains(&name) {
            bail!("{name:?} is a reserved inbox and cannot be registered");
        }
        if let Some(current) = self.registration(name)
            && current.session_id != registration.session_id
            && current.is_live()
        {
            bail!(
                "{name:?} is registered to live session {} (pid {}); release it there first",
                current.owner,
                current.pid
            );
        }
        let dir = self.registered_dir();
        fs::create_dir_all(&dir)?;
        let staged = dir.join(format!(".{name}.tmp"));
        fs::write(&staged, serde_json::to_vec(registration)?)?;
        fs::rename(&staged, dir.join(format!("{name}.json")))
            .with_context(|| format!("registering {name}"))
    }

    /// Drops `name` when `session_id` holds it.
    pub fn release(&self, name: &str, session_id: &str) -> Result<()> {
        let name = validate_name(name)?;
        match self.registration(name) {
            Some(current) if current.session_id == session_id => {
                match fs::remove_file(self.registered_dir().join(format!("{name}.json"))) {
                    Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
                    _ => Ok(()),
                }
            }
            Some(current) => bail!(
                "{name:?} is registered to {}, not this session",
                current.owner
            ),
            None => bail!("{name:?} is not registered"),
        }
    }

    /// The names `session_id` holds; its hook claims their mail.
    pub fn registered_names(&self, session_id: &str) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.registered_dir()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let bytes = fs::read(entry.path()).ok()?;
                let registration: Registration = serde_json::from_slice(&bytes).ok()?;
                (registration.session_id == session_id && validate_name(&registration.name).is_ok())
                    .then_some(registration.name)
            })
            .collect();
        names.sort();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(dir: &std::path::Path) -> Mailroom {
        Mailroom::new(dir.to_path_buf())
    }

    fn registration(name: &str, session_id: &str, pid: u32) -> Registration {
        Registration {
            name: name.into(),
            session_id: session_id.into(),
            owner: format!("owner-{session_id}"),
            pid,
        }
    }

    #[test]
    fn a_live_holder_keeps_its_name_and_a_dead_one_loses_it() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        let live_pid = std::process::id();
        room.register(&registration("zed", "sid-a", live_pid))
            .unwrap();
        // Idempotent for the holder.
        room.register(&registration("zed", "sid-a", live_pid))
            .unwrap();
        assert_eq!(room.registered_names("sid-a"), vec!["zed".to_string()]);

        let refused = room.register(&registration("zed", "sid-b", live_pid));
        assert!(refused.unwrap_err().to_string().contains("live session"));
        assert!(
            room.release("zed", "sid-b").is_err(),
            "only the holder releases"
        );

        // pid u32::MAX never names a live process.
        room.register(&registration("lane", "sid-a", u32::MAX))
            .unwrap();
        room.register(&registration("lane", "sid-b", live_pid))
            .unwrap();
        assert_eq!(room.registration("lane").unwrap().session_id, "sid-b");

        room.release("zed", "sid-a").unwrap();
        assert!(room.registered_names("sid-a").is_empty());
    }

    #[test]
    fn reserved_inboxes_cannot_be_registered() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        for name in RESERVED {
            assert!(room.register(&registration(name, "sid", 1)).is_err());
        }
    }
}
