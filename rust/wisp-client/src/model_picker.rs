//! Backend-catalog-driven model and effort selection. No configuration changes on navigation.

use std::collections::BTreeMap;

use wisp_protocol::commands::ModelConfiguration;
use wisp_protocol::events::{ModelCatalogEntry, ModelCatalogProvider, ModelCatalogSnapshot};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelPickerAction {
    None,
    Close,
    Refresh,
    Apply(ModelConfiguration),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelCommand {
    Picker,
    ProviderStatus,
    Configure(ModelConfiguration),
    Invalid(&'static str),
}

/// Recognize model-selection commands without reinterpreting other slash input.
pub fn command(input: &str) -> Option<ModelCommand> {
    if !input.trim_start().starts_with('/') {
        return None;
    }
    let parts: Vec<_> = input.split_whitespace().take(4).collect();
    match parts.as_slice() {
        ["/model"] => Some(ModelCommand::Picker),
        ["/provider"] => Some(ModelCommand::ProviderStatus),
        ["/provider", provider] => Some(ModelCommand::Configure(ModelConfiguration {
            provider: Some((*provider).into()),
            persist_model_selection: true,
            ..Default::default()
        })),
        ["/provider", ..] => Some(ModelCommand::Invalid("Usage: /provider [name]")),
        ["/model", model, rest @ ..] if rest.len() <= 1 => {
            let (provider, model) = match model.split_once("::") {
                Some(("", _)) | Some((_, "")) => {
                    return Some(ModelCommand::Invalid(
                        "Usage: /model [provider::]model [effort|-]",
                    ));
                }
                Some((provider, model)) => (Some(provider.into()), model),
                None => (None, *model),
            };
            let effort = rest.first().copied();
            Some(ModelCommand::Configure(ModelConfiguration {
                provider,
                model: Some(model.into()),
                effort: effort.filter(|value| *value != "-").map(str::to_owned),
                clear_effort: effort == Some("-"),
                persist_model_selection: true,
            }))
        }
        ["/model", ..] => Some(ModelCommand::Invalid(
            "Usage: /model [provider::]model [effort|-]",
        )),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelPickerRow {
    Provider(usize),
    Model { provider: usize, model: usize },
}

#[derive(Clone, Debug, Default)]
pub struct ModelPicker {
    catalog: Option<ModelCatalogSnapshot>,
    rows: Vec<ModelPickerRow>,
    selected: Option<usize>,
    efforts: BTreeMap<(String, String), Option<String>>,
    loading: bool,
}

impl ModelPicker {
    pub fn loading() -> Self {
        Self {
            loading: true,
            ..Self::default()
        }
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn catalog(&self) -> Option<&ModelCatalogSnapshot> {
        self.catalog.as_ref()
    }

    pub fn rows(&self) -> &[ModelPickerRow] {
        &self.rows
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn selected_key(&self) -> Option<(String, String)> {
        let (provider, model) = self.selected_model()?;
        Some((provider.name.clone(), model.id.clone()))
    }

    pub fn selected_model(&self) -> Option<(&ModelCatalogProvider, &ModelCatalogEntry)> {
        let ModelPickerRow::Model { provider, model } = self.rows.get(self.selected?)? else {
            return None;
        };
        let provider = self.catalog.as_ref()?.providers.get(*provider)?;
        provider
            .available
            .then_some((provider, provider.models.get(*model)?))
    }

    pub fn staged_effort(&self, provider: &str, model: &str) -> Option<&str> {
        self.efforts
            .iter()
            .find(|((p, m), _)| p == provider && m == model)
            .and_then(|(_, effort)| effort.as_deref())
    }

    pub fn select_mouse(&mut self, index: usize, applying: bool) -> bool {
        let Some(catalog) = &self.catalog else {
            return false;
        };
        let Some(ModelPickerRow::Model { provider, .. }) = self.rows.get(index) else {
            return false;
        };
        if applying || self.loading || !catalog.providers[*provider].available {
            return false;
        }
        self.selected = Some(index);
        true
    }

    pub fn invalidate(&mut self) {
        self.loading = true;
    }

    pub fn unavailable(&mut self) {
        self.catalog = None;
        self.rows.clear();
        self.selected = None;
        self.loading = false;
    }

    pub fn update_catalog(&mut self, catalog: ModelCatalogSnapshot) {
        let previous = self.selected_key();
        self.rows.clear();
        self.efforts.retain(|(provider, model), effort| {
            catalog
                .providers
                .iter()
                .find(|entry| &entry.name == provider)
                .and_then(|entry| entry.models.iter().find(|entry| &entry.id == model))
                .is_some_and(|entry| {
                    effort
                        .as_ref()
                        .is_none_or(|level| entry.effort_levels.contains(level))
                })
        });
        let current = (
            catalog.selection.provider.clone(),
            catalog.selection.catalog_model.clone(),
        );
        let mut initial = None;
        let mut retained = None;
        let mut first = None;
        for (provider_index, provider) in catalog.providers.iter().enumerate() {
            if provider.name == "fake" {
                continue;
            }
            self.rows.push(ModelPickerRow::Provider(provider_index));
            for (model_index, model) in provider.models.iter().enumerate() {
                let index = self.rows.len();
                self.rows.push(ModelPickerRow::Model {
                    provider: provider_index,
                    model: model_index,
                });
                if !provider.available {
                    continue;
                }
                first.get_or_insert(index);
                let key = (provider.name.clone(), model.id.clone());
                if previous.as_ref() == Some(&key) {
                    retained = Some(index);
                }
                if provider.name == current.0 && Some(&model.id) == current.1.as_ref() {
                    initial = Some(index);
                    self.efforts.entry(key).or_insert_with(|| {
                        catalog
                            .selection
                            .effort
                            .clone()
                            .filter(|level| model.effort_levels.contains(level))
                    });
                }
            }
        }
        self.selected = retained.or(initial).or(first);
        self.catalog = Some(catalog);
        self.loading = false;
    }

    pub fn move_by(&mut self, delta: isize) {
        if self.loading {
            return;
        }
        let Some(catalog) = &self.catalog else {
            return;
        };
        let selectable: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match row {
                ModelPickerRow::Model { provider, .. }
                    if catalog.providers[*provider].available =>
                {
                    Some(index)
                }
                _ => None,
            })
            .collect();
        if selectable.is_empty() {
            return;
        }
        let current = selectable
            .iter()
            .position(|index| Some(*index) == self.selected)
            .unwrap_or(0);
        let target = (current as isize)
            .saturating_add(delta)
            .clamp(0, selectable.len() as isize - 1);
        self.selected = Some(selectable[target as usize]);
    }

    pub fn change_effort(&mut self, delta: isize) {
        if self.loading {
            return;
        }
        let Some((provider, model)) = self.selected_model() else {
            return;
        };
        let key = (provider.name.clone(), model.id.clone());
        let choice = self.efforts.get(&key).and_then(Option::as_ref);
        let index = choice
            .and_then(|level| model.effort_levels.iter().position(|value| value == level))
            .map_or(0, |index| index + 1);
        let next = (index as isize)
            .saturating_add(delta)
            .clamp(0, model.effort_levels.len() as isize) as usize;
        let value = next
            .checked_sub(1)
            .map(|index| model.effort_levels[index].clone());
        self.efforts.insert(key, value);
    }

    pub fn apply_selected(&self) -> ModelPickerAction {
        if self.loading {
            return ModelPickerAction::None;
        }
        let Some((provider, model)) = self.selected_model() else {
            return ModelPickerAction::None;
        };
        let effort = self
            .efforts
            .get(&(provider.name.clone(), model.id.clone()))
            .cloned()
            .flatten();
        ModelPickerAction::Apply(ModelConfiguration {
            provider: Some(provider.name.clone()),
            model: Some(model.id.clone()),
            clear_effort: effort.is_none(),
            effort,
            persist_model_selection: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog() -> ModelCatalogSnapshot {
        serde_json::from_value(json!({
            "selection": {"provider":"alpha", "model":"alias", "effective_model":"one",
                "catalog_model":"one", "effort":"high"},
            "providers": [
                {"name":"fake", "display_name":"Development", "default_model":"fake",
                    "available":true, "models":[{"id":"fake", "effort_levels":[]}]},
                {"name":"alpha", "display_name":"Alpha", "default_model":"one",
                    "available":true, "models":[
                        {"id":"one", "effort_levels":["low", "high"]},
                        {"id":"two", "lifecycle":"preview", "effort_levels":[]}]},
                {"name":"missing", "display_name":"Missing", "default_model":"one",
                    "available":false, "models":[{"id":"one", "effort_levels":[]}]},
                {"name":"beta", "display_name":"Beta", "default_model":"one",
                    "available":true, "models":[{"id":"one", "lifecycle":"legacy", "effort_levels":["medium"]}]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn commands_preserve_custom_names_and_default_effort_intent() {
        assert_eq!(command("/model"), Some(ModelCommand::Picker));
        assert_eq!(command("/provider"), Some(ModelCommand::ProviderStatus));
        for (input, provider, model, effort, clear) in [
            ("/model custom/new", None, Some("custom/new"), None, false),
            (
                " /model beta::alias high ",
                Some("beta"),
                Some("alias"),
                Some("high"),
                false,
            ),
            ("/model alias -", None, Some("alias"), None, true),
            ("/provider beta", Some("beta"), None, None, false),
        ] {
            let Some(ModelCommand::Configure(value)) = command(input) else {
                panic!("{input}")
            };
            assert_eq!(value.provider.as_deref(), provider);
            assert_eq!(value.model.as_deref(), model);
            assert_eq!(value.effort.as_deref(), effort);
            assert_eq!(value.clear_effort, clear);
            assert!(value.persist_model_selection);
        }
        for input in [
            "/model ::name",
            "/model alpha::",
            "/model a b c d",
            "/provider a b",
        ] {
            assert!(matches!(command(input), Some(ModelCommand::Invalid(_))));
        }
        for input in ["/skill test", "/models", "describe /model"] {
            assert_eq!(command(input), None);
        }
    }

    #[test]
    fn alias_initial_selection_navigation_and_effort_are_staged() {
        let mut picker = ModelPicker::loading();
        picker.update_catalog(catalog());
        assert_eq!(picker.selected_key(), Some(("alpha".into(), "one".into())));
        assert!(
            matches!(picker.apply_selected(), ModelPickerAction::Apply(value) if value.effort.as_deref() == Some("high"))
        );
        picker.change_effort(-1);
        picker.move_by(1);
        picker.move_by(1); // Skips unavailable provider.
        assert_eq!(picker.selected_key(), Some(("beta".into(), "one".into())));
        picker.move_by(10); // Clamps; never wraps.
        assert_eq!(picker.selected_key(), Some(("beta".into(), "one".into())));
        picker.move_by(isize::MIN); // Skips development provider.
        assert!(
            matches!(picker.apply_selected(), ModelPickerAction::Apply(value) if value.effort.as_deref() == Some("low"))
        );
        picker.update_catalog(catalog()); // Refresh preserves staged effort.
        picker.change_effort(-1);
        picker.change_effort(-1);
        assert!(
            matches!(picker.apply_selected(), ModelPickerAction::Apply(value) if value.clear_effort && value.effort.is_none())
        );
        picker.move_by(isize::MAX);
        picker.move_by(-10);
        assert_eq!(picker.selected_key(), Some(("alpha".into(), "one".into())));
    }

    #[test]
    fn loading_and_unavailable_catalogs_cannot_apply() {
        let mut picker = ModelPicker::loading();
        assert_eq!(picker.apply_selected(), ModelPickerAction::None);
        picker.update_catalog(catalog());
        picker.invalidate();
        assert_eq!(picker.apply_selected(), ModelPickerAction::None);

        let mut unavailable = catalog();
        for provider in &mut unavailable.providers {
            provider.available = false;
        }
        picker.update_catalog(unavailable);
        assert_eq!(picker.apply_selected(), ModelPickerAction::None);
    }

    #[test]
    fn extreme_effort_steps_clamp_without_overflow() {
        let mut picker = ModelPicker::loading();
        picker.update_catalog(catalog());
        picker.change_effort(isize::MAX);
        assert!(
            matches!(picker.apply_selected(), ModelPickerAction::Apply(value) if value.effort.as_deref() == Some("high"))
        );
        picker.change_effort(isize::MIN);
        assert!(
            matches!(picker.apply_selected(), ModelPickerAction::Apply(value) if value.clear_effort && value.effort.is_none())
        );
    }
}
