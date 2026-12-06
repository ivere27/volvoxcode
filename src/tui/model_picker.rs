use crate::rpc::pb;

pub fn name(model: &pb::ModelOption) -> &str {
    if !model.label.is_empty() {
        &model.label
    } else if !model.sublabel.is_empty() {
        &model.sublabel
    } else {
        "Unknown model"
    }
}

pub fn title(model: &pb::ModelOption) -> String {
    let name = name(model);
    let detail = if !model.sublabel.is_empty() && model.sublabel != name {
        model.sublabel.as_str()
    } else if !model.label.is_empty() && model.label != name {
        model.label.as_str()
    } else {
        ""
    };
    if detail.is_empty() {
        name.into()
    } else {
        format!("{name} · {detail}")
    }
}

pub struct Level {
    pub id: Option<String>,
    pub label: String,
}

pub struct ModelChoice {
    pub id: Option<String>,
    pub levels: Vec<Level>,
    pub selected: usize,
    pub is_current: bool,
}

impl ModelChoice {
    pub fn new(id: Option<String>, values: &[pb::ThinkingOption], current: Option<&str>) -> Self {
        let mut levels = Vec::new();
        let mut matched_current = None;
        let mut matched_web_selected = None;
        for value in values.iter().filter(|v| !v.locked) {
            if value.level.is_empty() {
                continue;
            }
            let label = if value.label.is_empty() {
                value.level.as_str()
            } else {
                value.label.as_str()
            };
            // Positional IDs can shift when Google inserts a level. Match its observed label instead.
            let selection_id = if value.level.starts_with("option:") {
                label
            } else {
                value.level.as_str()
            };
            if current == Some(selection_id) && matched_current.is_none() {
                matched_current = Some(levels.len());
            }
            if value.selected && matched_web_selected.is_none() {
                matched_web_selected = Some(levels.len());
            }
            levels.push(Level {
                id: Some(selection_id.into()),
                label: label.into(),
            });
        }
        if levels.is_empty() {
            levels.push(Level {
                id: None,
                label: "Unavailable".into(),
            });
        }
        let selected = matched_current.or(matched_web_selected).unwrap_or(0);
        Self {
            id,
            levels,
            selected,
            is_current: false,
        }
    }

    pub fn with_current(mut self, is_current: bool) -> Self {
        self.is_current = is_current;
        self
    }

    pub fn shift(&mut self, right: bool) {
        if self.levels.len() <= 1 {
            return;
        }
        self.selected = if right {
            (self.selected + 1).min(self.levels.len() - 1)
        } else {
            self.selected.saturating_sub(1)
        };
    }

    pub fn level(&self) -> &Level {
        &self.levels[self.selected]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(level: &str, label: &str, selected: bool, locked: bool) -> pb::ThinkingOption {
        pb::ThinkingOption {
            level: level.into(),
            label: label.into(),
            selected,
            locked,
            ..Default::default()
        }
    }

    #[test]
    fn model_names_and_thinking_are_data_driven() {
        let m = pb::ModelOption {
            mode_id: "argon".into(),
            label: "4 Argon".into(),
            sublabel: "Code & analysis".into(),
            ..Default::default()
        };
        assert_eq!(name(&m), "4 Argon");
        assert_eq!(title(&m), "4 Argon · Code & analysis");
        let desc_only = pb::ModelOption {
            mode_id: "fallback".into(),
            sublabel: "Fallback model".into(),
            ..Default::default()
        };
        assert_eq!(name(&desc_only), "Fallback model");
        assert_eq!(title(&desc_only), "Fallback model");
        let mut choice = ModelChoice::new(
            Some("argon".into()),
            &[
                opt("low", "Low", true, false),
                opt("medium", "Medium", false, false),
                opt("high", "High", false, false),
                opt("locked", "Locked", false, true),
            ],
            None,
        );
        assert_eq!(choice.level().id.as_deref(), Some("low"));
        assert!(choice
            .levels
            .iter()
            .all(|l| l.id.is_some() && l.label != "Web default"));
        choice.shift(false);
        assert_eq!(choice.level().id.as_deref(), Some("low"));
        choice.shift(true);
        assert_eq!(choice.level().id.as_deref(), Some("medium"));
        choice.shift(true);
        assert_eq!(choice.level().id.as_deref(), Some("high"));
        choice.shift(true);
        assert_eq!(choice.level().id.as_deref(), Some("high"));
        choice.shift(false);
        assert_eq!(choice.level().id.as_deref(), Some("medium"));
        choice.shift(false);
        assert_eq!(choice.level().id.as_deref(), Some("low"));
        let fallback_to_web_selected = ModelChoice::new(
            Some("argon".into()),
            &[
                opt("low", "Low", false, false),
                opt("medium", "Medium", true, false),
                opt("high", "High", false, false),
            ],
            Some("extra"),
        );
        assert_eq!(
            fallback_to_web_selected.level().id.as_deref(),
            Some("medium")
        );
        let mut unavailable = ModelChoice::new(Some("fast".into()), &[], Some("high"));
        unavailable.shift(true);
        assert!(unavailable.level().id.is_none());
        assert_eq!(unavailable.level().label, "Unavailable");
    }

    #[test]
    fn fourth_level_and_new_model_require_no_code_change() {
        let model = pb::ModelOption {
            mode_id: "future-hydrogen".into(),
            label: "4.0 Hydrogen".into(),
            sublabel: "Everyday help".into(),
            ..Default::default()
        };
        assert_eq!(name(&model), "4.0 Hydrogen");
        let levels = vec![
            opt("option:0", "Low", true, false),
            opt("option:1", "Medium", false, false),
            opt("option:2", "High", false, false),
            opt("option:3", "Ultra", false, false),
        ];
        let mut choice = ModelChoice::new(Some("future-hydrogen".into()), &levels, None);
        for _ in 0..3 {
            choice.shift(true);
        }
        assert_eq!(choice.level().id.as_deref(), Some("Ultra"));
        let reordered = vec![
            opt("option:0", "Ultra", false, false),
            opt("option:1", "Low", false, false),
        ];
        let after = ModelChoice::new(Some("future-hydrogen".into()), &reordered, Some("Ultra"));
        assert_eq!(after.level().label, "Ultra");
    }
}
