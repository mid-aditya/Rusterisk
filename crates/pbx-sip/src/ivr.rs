use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pbx_media::dtmf::DtmfDigit;
use pbx_media::playback::{AudioClip, Playlist};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const HISTORY_LIMIT: usize = 32;
const MAX_STATE_BYTES: u64 = 256 * 1024;
const MAX_WAV_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum IvrError {
    #[error("{0}")]
    Invalid(String),
    #[error("The live menu changed. Reload before publishing or restoring a version.")]
    Conflict,
    #[error("That version is no longer in the history.")]
    MissingVersion,
    #[error("IVR storage is unavailable")]
    Storage(#[from] io::Error),
    #[error("IVR history is invalid")]
    History(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IvrMenu {
    pub context: String,
    pub extension: String,
    pub greeting: String,
    pub choices: Vec<IvrChoice>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IvrChoice {
    pub digit: char,
    pub prompt: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IvrVersion {
    pub id: u64,
    pub created_at: String,
    pub restored_from: Option<u64>,
    pub published_by: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct IvrRevision {
    #[serde(flatten)]
    pub version: IvrVersion,
    pub menu: IvrMenu,
}

#[derive(Serialize)]
pub struct IvrSnapshot {
    pub active: Option<IvrRevision>,
    pub versions: Vec<IvrVersion>,
}

#[derive(Serialize)]
pub struct IvrSimulation {
    pub greeting: String,
    pub digit: Option<char>,
    pub prompt: Option<String>,
}

pub(crate) struct PreparedMenu {
    pub(crate) greeting: Playlist,
    prompts: HashMap<char, (String, Playlist)>,
}

impl PreparedMenu {
    pub(crate) fn prompt(&self, digit: DtmfDigit) -> Option<&Playlist> {
        self.prompts
            .get(&digit.as_char())
            .map(|(_, playlist)| playlist)
    }
}

#[derive(Default)]
struct State {
    history: Vec<IvrRevision>,
    active: Option<Arc<PreparedMenu>>,
}

pub struct IvrStore {
    path: PathBuf,
    sound_dir: PathBuf,
    state: Mutex<State>,
}

impl IvrStore {
    pub fn open(path: impl Into<PathBuf>, sound_dir: impl AsRef<Path>) -> Result<Self, IvrError> {
        let mut store = Self {
            path: path.into(),
            sound_dir: fs::canonicalize(sound_dir)?,
            state: Mutex::default(),
        };
        if !store.sound_dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IVR sound directory is not a directory",
            )
            .into());
        }
        let history: Vec<IvrRevision> = match File::open(&store.path) {
            Ok(file) => serde_json::from_slice(&read_bounded(file, MAX_STATE_BYTES)?)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        if history.len() > HISTORY_LIMIT
            || history.iter().any(|entry| entry.version.id == 0)
            || history
                .windows(2)
                .any(|pair| pair[0].version.id <= pair[1].version.id)
        {
            return Err(invalid(
                "IVR history has invalid revision numbers or length.",
            ));
        }
        let active = history
            .first()
            .map(|revision| store.prepare(&revision.menu))
            .transpose()?
            .map(Arc::new);
        store.state = Mutex::new(State { history, active });
        Ok(store)
    }

    pub fn snapshot(&self) -> Result<IvrSnapshot, IvrError> {
        let state = self.lock()?;
        Ok(snapshot(&state))
    }

    pub fn simulate(&self, menu: &IvrMenu, digit: Option<char>) -> Result<IvrSimulation, IvrError> {
        if digit.is_some_and(|digit| !is_key(digit)) {
            return Err(invalid("Choose a digit from 0 to 9, * or #."));
        }
        let prepared = self.prepare(menu)?;
        Ok(IvrSimulation {
            greeting: menu.greeting.clone(),
            digit,
            prompt: digit
                .and_then(|key| prepared.prompts.get(&key))
                .map(|(name, _)| name.clone()),
        })
    }

    pub fn publish(
        &self,
        base: Option<u64>,
        menu: IvrMenu,
        actor: String,
    ) -> Result<IvrSnapshot, IvrError> {
        let active = Arc::new(self.prepare(&menu)?);
        self.save(base, menu, actor, None, active)
    }

    pub fn rollback(
        &self,
        base: Option<u64>,
        version: u64,
        actor: String,
    ) -> Result<IvrSnapshot, IvrError> {
        let menu = self
            .lock()?
            .history
            .iter()
            .find(|entry| entry.version.id == version)
            .ok_or(IvrError::MissingVersion)?
            .menu
            .clone();
        let active = Arc::new(self.prepare(&menu)?);
        self.save(base, menu, actor, Some(version), active)
    }

    pub(crate) fn route(&self, context: &str, extension: &str) -> Option<Arc<PreparedMenu>> {
        let state = self.lock().ok()?;
        let menu = &state.history.first()?.menu;
        if menu.context == context && menu.extension == extension {
            state.active.clone()
        } else {
            None
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, State>, IvrError> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("IVR state lock poisoned").into())
    }

    fn save(
        &self,
        base: Option<u64>,
        menu: IvrMenu,
        actor: String,
        restored_from: Option<u64>,
        active: Arc<PreparedMenu>,
    ) -> Result<IvrSnapshot, IvrError> {
        let mut state = self.lock()?;
        let current = state.history.first().map(|entry| entry.version.id);
        if current != base {
            return Err(IvrError::Conflict);
        }
        let id = current
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("IVR revision number exhausted."))?;
        let entry = IvrRevision {
            version: IvrVersion {
                id,
                created_at: chrono::Utc::now().to_rfc3339(),
                restored_from,
                published_by: actor.chars().take(128).collect(),
            },
            menu,
        };
        let mut history = Vec::with_capacity(HISTORY_LIMIT);
        history.push(entry);
        history.extend(state.history.iter().take(HISTORY_LIMIT - 1).cloned());
        let bytes = serde_json::to_vec(&history)?;
        let temp = self.path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let write = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write.and_then(|()| fs::rename(&temp, &self.path)) {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        *state = State {
            history,
            active: Some(active),
        };
        Ok(snapshot(&state))
    }

    fn prepare(&self, menu: &IvrMenu) -> Result<PreparedMenu, IvrError> {
        if menu.context.is_empty()
            || menu.context.len() > 64
            || !menu.context.bytes().all(name_byte)
        {
            return Err(invalid(
                "Use 1 to 64 letters, numbers, underscores or hyphens for the context.",
            ));
        }
        if menu.extension.is_empty()
            || menu.extension.len() > 32
            || !menu.extension.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid("Use 1 to 32 digits for the extension."));
        }
        if menu.choices.len() > 12 {
            return Err(invalid("The menu supports up to 12 keypad choices."));
        }
        let mut seen = HashSet::new();
        for choice in &menu.choices {
            if !is_key(choice.digit) || !seen.insert(choice.digit) {
                return Err(invalid(
                    "Each choice must have a unique key from 0 to 9, * or #.",
                ));
            }
        }
        let greeting = self.load_prompt(&menu.greeting)?;
        let mut prompts = HashMap::with_capacity(menu.choices.len());
        for choice in &menu.choices {
            prompts.insert(
                choice.digit,
                (choice.prompt.clone(), self.load_prompt(&choice.prompt)?),
            );
        }
        Ok(PreparedMenu { greeting, prompts })
    }

    fn load_prompt(&self, name: &str) -> Result<Playlist, IvrError> {
        let valid = name.len() <= 104
            && name
                .strip_suffix(".wav")
                .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(name_byte));
        if !valid {
            return Err(invalid("Use a .wav filename with only letters, numbers, underscores or hyphens before the extension."));
        }
        let unreadable = || {
            invalid(format!(
                "Cannot read prompt '{name}' from the sound directory."
            ))
        };
        let path = self
            .sound_dir
            .join(name)
            .canonicalize()
            .map_err(|_| unreadable())?;
        if !path.starts_with(&self.sound_dir) || !path.is_file() {
            return Err(unreadable());
        }
        let bytes = read_bounded(File::open(path).map_err(|_| unreadable())?, MAX_WAV_BYTES)
            .map_err(|_| {
                invalid(format!(
                    "Prompt '{name}' could not be read or exceeds 2 MiB."
                ))
            })?;
        let clip = AudioClip::from_wav(&bytes)
            .map_err(|_| invalid(format!("Prompt '{name}' is not a supported WAV file.")))?;
        Ok(Playlist::from_clip(clip, false))
    }
}

fn snapshot(state: &State) -> IvrSnapshot {
    IvrSnapshot {
        active: state.history.first().cloned(),
        versions: state
            .history
            .iter()
            .map(|entry| entry.version.clone())
            .collect(),
    }
}

fn invalid(message: impl Into<String>) -> IvrError {
    IvrError::Invalid(message.into())
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn is_key(key: char) -> bool {
    matches!(key, '0'..='9' | '*' | '#')
}

fn read_bounded(file: File, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IVR file exceeds size limit",
        ));
    }
    Ok(bytes)
}
