//! Account selections are local metadata. Discord credentials live in the OS store.

use super::*;
use serde::{Deserialize, Serialize};
use std::path::Path;

const FILE: &str = "discord-profiles.json";

#[derive(Deserialize, Serialize)]
struct Slot {
    id: String,
    label: String,
}

#[derive(Deserialize, Serialize)]
struct Profiles {
    active: String,
    slots: Vec<Slot>,
}

impl Default for Profiles {
    fn default() -> Self {
        Self {
            active: String::new(),
            slots: vec![Slot {
                id: String::new(),
                label: "Primary account".into(),
            }],
        }
    }
}

impl Profiles {
    fn read(base: &Path) -> Result<Self> {
        let bytes = match std::fs::read(base.join(FILE)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).context("could not read Discord accounts"),
        };
        let profiles: Self =
            serde_json::from_slice(&bytes).context("could not read Discord accounts")?;
        let mut ids = std::collections::HashSet::new();
        for slot in &profiles.slots {
            if !slot.id.is_empty()
                && (slot.id.len() != 32 || !slot.id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                anyhow::bail!("invalid Discord account profile");
            }
            if !ids.insert(slot.id.to_ascii_lowercase()) {
                anyhow::bail!("duplicate Discord account profile");
            }
        }
        if !ids.contains("") || !profiles.slots.iter().any(|slot| slot.id == profiles.active) {
            anyhow::bail!("the selected Discord account profile is missing");
        }
        Ok(profiles)
    }

    fn write(&self, base: &Path) -> Result<()> {
        theme_pack::write_atomic(&base.join(FILE), &serde_json::to_vec(self)?)
            .map_err(anyhow::Error::msg)
    }
}

pub(super) struct Accounts {
    base: PathBuf,
    profiles: Profiles,
    pub restarting: bool,
}

impl Accounts {
    pub fn open(base: PathBuf) -> Result<Self> {
        let profiles = Profiles::read(&base)?;
        Ok(Self {
            base,
            profiles,
            restarting: false,
        })
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn selected(&self) -> &str {
        &self.profiles.active
    }

    pub fn directory(&self) -> PathBuf {
        self.directory_for(self.selected())
    }

    fn directory_for(&self, id: &str) -> PathBuf {
        if id.is_empty() {
            self.base.clone()
        } else {
            self.base.join("discord-profiles").join(id)
        }
    }

    fn lock(&self) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.base)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.base.join("discord-profiles.lock"))?;
        file.lock()?;
        Ok(file)
    }

    fn activate(&mut self, slot: Option<&str>) -> Result<()> {
        let _lock = self.lock()?;
        let mut next = Profiles::read(&self.base)?;
        let chosen = if let Some(id) = slot {
            if !next.slots.iter().any(|slot| slot.id == id) {
                anyhow::bail!("This account is unavailable. Reopen the account switcher.");
            }
            id.to_owned()
        } else {
            use ring::rand::SecureRandom;
            let mut random = [0u8; 16];
            ring::rand::SystemRandom::new()
                .fill(&mut random)
                .map_err(|_| anyhow::anyhow!("could not create a Discord account profile"))?;
            let id = hex::encode(random);
            next.slots.push(Slot {
                id: id.clone(),
                label: "New Discord account".into(),
            });
            let previous = Layout::read(&self.directory());
            // Carry device appearance into a new profile. Account content starts empty.
            let mut fresh = Layout {
                animate: previous.animate,
                zoom: previous.zoom,
                text_size: previous.text_size,
                theme: previous.theme,
                custom_themes: previous.custom_themes,
                theme_pack: previous.theme_pack,
                gpu_rendering: previous.gpu_rendering,
                gpu_encoding: previous.gpu_encoding,
                window: previous.window,
                system_title_bar: previous.system_title_bar,
                close_to_tray: previous.close_to_tray,
                ..Default::default()
            };
            release_updates::copy_preferences(&mut fresh, &Layout::read(&self.base));
            fresh
                .try_write(&self.directory_for(&id))
                .map_err(anyhow::Error::msg)?;
            id
        };
        next.active = chosen;
        next.write(&self.base)?;
        self.profiles = next;
        self.restarting = true;
        Ok(())
    }

    pub fn remember(&mut self, label: &str) -> Result<bool> {
        let id = self.selected().to_owned();
        if self.restarting
            || label.is_empty()
            || self
                .profiles
                .slots
                .iter()
                .any(|slot| slot.id == id && slot.label == label)
        {
            return Ok(false);
        }
        let _lock = self.lock()?;
        let mut next = Profiles::read(&self.base)?;
        if let Some(slot) = next.slots.iter_mut().find(|slot| slot.id == id) {
            slot.label = label.into();
            next.write(&self.base)?;
            self.profiles.slots = next.slots;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn show(&self, window: &YapfastWindow) {
        let rows = self
            .profiles
            .slots
            .iter()
            .map(|slot| AccountChoice {
                id: slot.id.as_str().into(),
                label: slot.label.as_str().into(),
                current: slot.id == self.profiles.active,
            })
            .collect::<Vec<_>>();
        window.set_accounts(ModelRc::new(VecModel::from(rows)));
    }
}

pub(super) fn bind(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    let weak = Rc::downgrade(adapter);
    window.on_choose_account(move |slot, add| {
        let Some(adapter) = weak.upgrade() else {
            return;
        };
        let mut a = adapter.borrow_mut();
        let Some(window) = a.window.upgrade() else {
            return;
        };
        let state = &a.app.state;
        let error = if state.voice.active() {
            Some("Leave the call before switching accounts.")
        } else if state.busy
            || state.sending.is_some()
            || state.has_unfinished_content()
            || window.get_profile_draft_pending()
            || window.get_timezone_editor_open()
        {
            Some("Finish your draft or pending action before switching accounts.")
        } else {
            None
        };
        if let Some(error) = error {
            window.set_account_switch_error(error.into());
            return;
        }
        if let Some(accounts) = a.accounts.as_mut() {
            match accounts.activate((!add).then_some(slot.as_str())) {
                Ok(()) => {
                    let _ = slint::quit_event_loop();
                }
                Err(error) => {
                    tracing::warn!(%error, "could not switch Discord accounts");
                    window.set_account_switch_error("Could not switch accounts. Try again.".into());
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_switch_preserves_legacy_and_persists_isolated_profiles() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        Layout {
            harmony_release_downloads: Some(false),
            pinned: vec!["d:private".into()],
            ..Default::default()
        }
        .write(base);
        let mut accounts = Accounts::open(base.into()).unwrap();
        assert_eq!(accounts.directory(), base);
        accounts.remember("First").unwrap();
        accounts.activate(None).unwrap();
        let secondary = accounts.selected().to_owned();
        assert_eq!(secondary.len(), 32);
        assert!(
            accounts
                .directory()
                .starts_with(base.join("discord-profiles"))
        );
        let secondary_layout = Layout::read(&accounts.directory());
        assert_eq!(secondary_layout.harmony_release_downloads, Some(false));
        assert!(secondary_layout.pinned.is_empty());
        let mut restored = Accounts::open(base.into()).unwrap();
        assert_eq!(restored.selected(), secondary);
        restored.remember("Second").unwrap();
        assert_eq!(restored.profiles.slots[1].label, "Second");
        assert!(restored.activate(Some("../not-a-profile")).is_err());
        restored.activate(Some("")).unwrap();
        assert_eq!(restored.directory(), base);
        assert_eq!(restored.profiles.slots[0].label, "First");
    }
}
