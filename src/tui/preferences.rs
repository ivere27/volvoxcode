//! Thin-client TUI local preferences stored atomically in `<VOLVOXCODE_HOME>/tui.json`
//! without opening the daemon's `state.sqlite3` database.
use super::editor::Draft;
use super::layout::InspectorConfig;
use crate::domain::*;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub const MAX_PINNED_RECENT_MENTIONS: usize = 2;
const MAX_STORED_RECENT_MENTIONS: usize = 8;
const MAX_STORED_RECENT_HASH_ENTRIES: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelPreference {
    pub model: Option<String>,
    pub thinking: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecentMentionKind {
    File,
    Git,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecentMention {
    pub display: String,
    pub kind: RecentMentionKind,
    #[serde(default)]
    pub detail: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct PreferencesData {
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    debug_level: u8,
    #[serde(default)]
    temporary: bool,
    #[serde(default)]
    inspector: InspectorConfig,
    #[serde(default)]
    thoughts_config: Option<ThoughtsConfig>,
    #[serde(default)]
    execution_policy: Option<crate::agent::sandbox::ExecutionPolicy>,
    #[serde(default)]
    model_selection: BTreeMap<String, ModelPreference>,
    #[serde(default)]
    history: BTreeMap<String, Vec<Draft>>,
    #[serde(default)]
    recent_mentions: BTreeMap<String, Vec<RecentMention>>,
    #[serde(default)]
    recent_hash_entries: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    first_run_done: bool,
}

pub struct Preferences {
    path: PathBuf,
}

impl Preferences {
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root).map_err(ServiceError::storage)?;
        Ok(Self {
            path: root.join("tui.json"),
        })
    }

    pub fn root(&self) -> Option<&Path> {
        self.path.parent()
    }

    fn load(&self) -> Result<PreferencesData> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => Ok(serde_json::from_str::<PreferencesData>(&raw).unwrap_or_default()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(PreferencesData::default())
            }
            Err(err) => Err(ServiceError::storage(err)),
        }
    }

    fn save(&self, data: &PreferencesData) -> Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(ServiceError::storage)?;
        }
        let body = serde_json::to_vec_pretty(data).map_err(ServiceError::storage)?;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("json.{}.{n}.tmp", std::process::id()));
        fs::write(&tmp, body).map_err(ServiceError::storage)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            ServiceError::storage(err)
        })?;
        Ok(())
    }

    fn update<T>(&self, mut f: impl FnMut(&mut PreferencesData) -> T) -> Result<T> {
        let mut data = self.load()?;
        let out = f(&mut data);
        self.save(&data)?;
        Ok(out)
    }

    fn key(account: &str, workspace: &Path) -> String {
        digest(
            serde_json::json!([account, workspace])
                .to_string()
                .as_bytes(),
        )
    }

    fn workspace_key(workspace: &Path) -> String {
        digest(serde_json::json!([workspace]).to_string().as_bytes())
    }

    pub(super) fn recent_mentions(&self, workspace: &Path) -> Result<Vec<RecentMention>> {
        let data = self.load()?;
        Ok(data
            .recent_mentions
            .get(&Self::workspace_key(workspace))
            .cloned()
            .unwrap_or_default())
    }

    pub(super) fn record_recent_mention(
        &self,
        workspace: &Path,
        mention: &RecentMention,
    ) -> Result<Vec<RecentMention>> {
        let key = Self::workspace_key(workspace);
        self.update(|data| {
            let items = data.recent_mentions.entry(key.clone()).or_default();
            push_recent_mention(items, mention);
            items.clone()
        })
    }

    pub(super) fn recent_hash_entries(&self, workspace: &Path) -> Result<Vec<String>> {
        let data = self.load()?;
        Ok(data
            .recent_hash_entries
            .get(&Self::workspace_key(workspace))
            .cloned()
            .unwrap_or_default())
    }

    pub(super) fn record_recent_hash_entry(
        &self,
        workspace: &Path,
        name: &str,
    ) -> Result<Vec<String>> {
        let key = Self::workspace_key(workspace);
        self.update(|data| {
            let items = data.recent_hash_entries.entry(key.clone()).or_default();
            push_recent_hash_entry(items, name);
            items.clone()
        })
    }

    pub(super) fn first_run_done(&self) -> Result<bool> {
        Ok(self.load()?.first_run_done)
    }

    pub(super) fn set_first_run_done(&self, done: bool) -> Result<()> {
        self.update(|data| data.first_run_done = done)
    }

    pub(super) fn history(&self, account: &str, workspace: &Path) -> Result<Vec<Draft>> {
        let data = self.load()?;
        Ok(data
            .history
            .get(&Self::key(account, workspace))
            .cloned()
            .unwrap_or_default())
    }

    pub(super) fn record(
        &self,
        account: &str,
        workspace: &Path,
        input: &Draft,
    ) -> Result<Vec<Draft>> {
        let key = Self::key(account, workspace);
        self.update(|data| {
            let history = data.history.entry(key.clone()).or_default();
            append(history, input);
            history.clone()
        })
    }

    pub fn theme(&self) -> String {
        self.load()
            .ok()
            .and_then(|d| d.theme)
            .unwrap_or_else(|| "terminal".into())
    }

    pub fn set_theme(&self, theme: &str) -> Result<()> {
        self.update(|data| data.theme = Some(theme.to_owned()))
    }

    pub fn debug_level(&self) -> u8 {
        self.load().map(|d| d.debug_level.min(2)).unwrap_or(0)
    }

    pub fn set_debug_level(&self, level: u8) -> Result<()> {
        self.update(|data| data.debug_level = level.min(2))
    }

    pub fn temporary(&self) -> bool {
        self.load().map(|d| d.temporary).unwrap_or(false)
    }

    pub fn set_temporary(&self, temporary: bool) -> Result<()> {
        self.update(|data| data.temporary = temporary)
    }

    pub fn inspector_config(&self) -> InspectorConfig {
        self.load()
            .map(|d| d.inspector.normalized())
            .unwrap_or_default()
    }

    pub fn set_inspector_config(&self, config: &InspectorConfig) -> Result<()> {
        let normalized = config.normalized();
        self.update(|data| data.inspector = normalized)
    }

    pub fn thoughts_config(&self) -> ThoughtsConfig {
        self.load()
            .ok()
            .and_then(|d| d.thoughts_config)
            .unwrap_or_default()
            .normalized()
    }

    pub fn set_thoughts_config(&self, config: &ThoughtsConfig) -> Result<()> {
        let normalized = config.normalized();
        self.update(|data| data.thoughts_config = Some(normalized))
    }

    pub fn execution_policy(&self) -> Option<crate::agent::sandbox::ExecutionPolicy> {
        self.load().ok().and_then(|d| d.execution_policy)
    }

    pub fn set_execution_policy(
        &self,
        policy: crate::agent::sandbox::ExecutionPolicy,
    ) -> Result<()> {
        self.update(|data| data.execution_policy = Some(policy.clone()))
    }

    /// Update only `shell_rules` inside saved execution policy so temporary mode switches
    /// (`--yolo`) or `/resume` states never clobber persisted policy settings.
    pub fn set_shell_rules(
        &self,
        shell_rules: crate::agent::sandbox::ShellCommandRules,
    ) -> Result<()> {
        let mut policy = self
            .execution_policy()
            .unwrap_or_else(crate::agent::sandbox::ExecutionPolicy::default_coding);
        policy.approval.shell_rules = shell_rules;
        self.set_execution_policy(policy)
    }

    pub fn model_selection(&self, account: &str) -> ModelPreference {
        self.load()
            .ok()
            .and_then(|d| d.model_selection.get(account).cloned())
            .unwrap_or_default()
    }

    pub fn set_model_selection(
        &self,
        account: &str,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> Result<()> {
        let pref = ModelPreference {
            model: model.map(str::to_owned),
            thinking: thinking.map(str::to_owned),
        };
        self.update(|data| {
            data.model_selection
                .insert(account.to_owned(), pref.clone());
        })
    }
}

pub(super) fn push_recent_mention(items: &mut Vec<RecentMention>, mention: &RecentMention) {
    if mention.display.is_empty() {
        return;
    }
    items.retain(|existing| existing.display != mention.display);
    items.insert(0, mention.clone());
    if items.len() > MAX_STORED_RECENT_MENTIONS {
        items.truncate(MAX_STORED_RECENT_MENTIONS);
    }
}

pub(super) fn push_recent_hash_entry(items: &mut Vec<String>, name: &str) {
    if name.is_empty() {
        return;
    }
    items.retain(|existing| existing != name);
    items.insert(0, name.to_owned());
    if items.len() > MAX_STORED_RECENT_HASH_ENTRIES {
        items.truncate(MAX_STORED_RECENT_HASH_ENTRIES);
    }
}

pub(super) fn append(history: &mut Vec<Draft>, input: &Draft) {
    if input.text.is_empty() || history.last().is_some_and(|s| s == input) {
        return;
    }
    history.push(input.clone());
    while history.len() > 200
        || history.iter().map(|draft| draft.text.len()).sum::<usize>() > 128 * 1024
    {
        history.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_and_theme_survive_restart_without_crossing_workspaces_or_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let a = Preferences::open(dir.path()).unwrap();
        let b = Preferences::open(dir.path()).unwrap();
        a.record("a", Path::new("/one"), &Draft::plain("first".into()))
            .unwrap();
        b.record("a", Path::new("/one"), &Draft::plain("/model".into()))
            .unwrap();
        a.record("a", Path::new("/one"), &Draft::plain("/model".into()))
            .unwrap();
        assert_eq!(
            a.history("a", Path::new("/one")).unwrap(),
            vec![Draft::plain("first".into()), Draft::plain("/model".into())]
        );
        assert!(a.history("b", Path::new("/one")).unwrap().is_empty());
        assert!(a.history("a", Path::new("/two")).unwrap().is_empty());
        a.set_theme("nord").unwrap();
        assert_eq!(b.theme(), "nord");
        assert_eq!(a.debug_level(), 0);
        a.set_debug_level(2).unwrap();
        assert_eq!(b.debug_level(), 2);
        a.set_debug_level(9).unwrap();
        assert_eq!(b.debug_level(), 2);
        a.set_debug_level(0).unwrap();
        assert_eq!(b.debug_level(), 0);
        assert!(!a.temporary());
        a.set_temporary(true).unwrap();
        assert!(b.temporary());
        assert!(Preferences::open(dir.path()).unwrap().temporary());
        a.set_temporary(false).unwrap();
        assert!(!b.temporary());
        a.set_model_selection("a", Some("gemini-pro"), Some("high"))
            .unwrap();
        assert_eq!(
            b.model_selection("a"),
            ModelPreference {
                model: Some("gemini-pro".into()),
                thinking: Some("high".into()),
            }
        );
        assert_eq!(b.model_selection("other"), ModelPreference::default());
        a.set_model_selection("a", None, None).unwrap();
        assert_eq!(b.model_selection("a"), ModelPreference::default());
        let mut editor = super::super::editor::Editor::default();
        editor.paste(&"@literal ".repeat(130));
        let pasted = editor.draft();
        a.record("a", Path::new("/one"), &pasted).unwrap();
        assert_eq!(
            Preferences::open(dir.path())
                .unwrap()
                .history("a", Path::new("/one"))
                .unwrap()
                .last(),
            Some(&pasted)
        );

        // Recent mentions persist per workspace and move duplicates to front
        let m1 = RecentMention {
            display: "src/a.rs".into(),
            kind: RecentMentionKind::File,
            detail: "/one/src/a.rs".into(),
        };
        let m2 = RecentMention {
            display: "git:diff+".into(),
            kind: RecentMentionKind::Git,
            detail: "Unstaged git diff with tree-sitter AST context".into(),
        };
        a.record_recent_mention(Path::new("/one"), &m1).unwrap();
        a.record_recent_mention(Path::new("/one"), &m2).unwrap();
        a.record_recent_mention(Path::new("/one"), &m1).unwrap();
        assert_eq!(
            Preferences::open(dir.path())
                .unwrap()
                .recent_mentions(Path::new("/one"))
                .unwrap(),
            vec![m1, m2]
        );
        assert!(a.recent_mentions(Path::new("/two")).unwrap().is_empty());
        a.record_recent_hash_entry(Path::new("/one"), "alpha")
            .unwrap();
        a.record_recent_hash_entry(Path::new("/one"), "beta")
            .unwrap();
        a.record_recent_hash_entry(Path::new("/one"), "alpha")
            .unwrap();
        assert_eq!(
            Preferences::open(dir.path())
                .unwrap()
                .recent_hash_entries(Path::new("/one"))
                .unwrap(),
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
        assert!(a.recent_hash_entries(Path::new("/two")).unwrap().is_empty());
        assert!(!a.first_run_done().unwrap());
        a.set_first_run_done(true).unwrap();
        assert!(b.first_run_done().unwrap());
        assert!(Preferences::open(dir.path())
            .unwrap()
            .first_run_done()
            .unwrap());
        assert!(
            !dir.path().join("state.sqlite3").exists(),
            "TUI preferences must not open or create daemon state.sqlite3"
        );
    }

    #[test]
    fn inspector_config_persists_clamps_and_handles_partial_json() {
        use super::super::layout::{AfterTurnPolicy, InspectorConfig, InspectorMode};

        let dir = tempfile::tempdir().unwrap();
        let a = Preferences::open(dir.path()).unwrap();
        let b = Preferences::open(dir.path()).unwrap();
        assert_eq!(a.inspector_config(), InspectorConfig::default());

        let custom = InspectorConfig {
            mode: InspectorMode::Side,
            width_pct: 64,
            after_turn: AfterTurnPolicy::Collapse,
            follow: false,
            min_split_width: 112,
        };
        a.set_inspector_config(&custom).unwrap();
        assert_eq!(b.inspector_config(), custom);
        assert_eq!(
            Preferences::open(dir.path()).unwrap().inspector_config(),
            custom
        );

        // Out-of-range values are clamped on write and read.
        a.set_inspector_config(&InspectorConfig {
            mode: InspectorMode::Inline,
            width_pct: 99,
            after_turn: AfterTurnPolicy::Keep,
            follow: true,
            min_split_width: 20,
        })
        .unwrap();
        let clamped = b.inspector_config();
        assert_eq!(clamped.width_pct, 70);
        assert_eq!(clamped.min_split_width, 73);

        // Partial JSON recovers defaults for omitted fields via #[serde(default)].
        fs::write(&a.path, r#"{"inspector":{"mode":"off"}}"#).unwrap();
        let partial = b.inspector_config();
        assert_eq!(partial.mode, InspectorMode::Off);
        assert_eq!(partial.width_pct, 55);
        assert_eq!(partial.after_turn, AfterTurnPolicy::Fit);
        assert!(partial.follow);
        assert_eq!(partial.min_split_width, 100);
    }
}
