//! One overlay surface, two deliberately separate submit paths.
use super::*;
use crate::native_overlay::{GameDialog, Person};

pub(super) struct Players {
    prompt: String,
    allowed: Vec<String>,
    selected: Vec<String>,
    min: usize,
    max: usize,
}

impl Players {
    pub(super) fn new(row: &Json) -> Self {
        let ids = |key| {
            row.items(key)
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        };
        Self {
            prompt: row.text("prompt").unwrap_or_default().into(),
            allowed: ids("allowed"),
            selected: ids("initial"),
            min: row.number("min").unwrap_or_default() as usize,
            max: row.number("max").unwrap_or_default() as usize,
        }
    }
    fn valid(&self) -> bool {
        self.max > 0 && (self.min..=self.max).contains(&self.selected.len())
    }
}

impl Controller {
    pub(in super::super) fn game_dialog(
        &self,
        options: &[(String, String)],
        avatars: &HashMap<String, i32>,
    ) -> Option<GameDialog> {
        if !self.runtime_picker_supported() {
            return None;
        }
        let row = self.runtime_invites.rows.iter().find(|r| r.choosing())?;
        let players = row.players.as_ref();
        let friends: HashMap<_, _> = self
            .runtime_invites
            .friends
            .as_ref()
            .into_iter()
            .flat_map(|f| f.items(""))
            .filter_map(|f| Some((f.text("xuid")?, f)))
            .collect();
        let names: HashMap<_, _> = options
            .iter()
            .map(|(id, name)| (id.as_str(), name.as_str()))
            .collect();
        let ids: Vec<_> = match players {
            Some(p) => p.allowed.iter().collect(),
            None => options.iter().map(|(id, _)| id).collect(),
        };
        let query = row.query.to_lowercase();
        let people: Vec<_> = ids
            .into_iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let name = names.get(id.as_str()).copied().unwrap_or(id);
                if !name.to_lowercase().contains(&query) {
                    return None;
                }
                let info = friends.get(id.as_str());
                let selected = match players {
                    Some(p) => p.selected.contains(id),
                    None => row
                        .choice
                        .as_deref()
                        .is_some_and(|csv| csv.split(',').any(|key| key == id)),
                };
                let person = Person {
                    token: avatars.get(id).copied().unwrap_or(0),
                    name: name.into(),
                    presence: info
                        .and_then(|v| v.text("presence"))
                        .unwrap_or_default()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(120)
                        .collect(),
                    online: info.and_then(|v| v.flag("online")) == Some(true),
                };
                Some((index as i32, person, selected))
            })
            .collect();
        let (heading, mut prompt, subtitle, valid) = if let Some(p) = players {
            (
                "native.choose_players",
                p.prompt.clone(),
                self.lang.t_values(
                    "native.player_limits",
                    &[
                        ("min", &p.min.to_string()),
                        ("max", &p.max.to_string()),
                        ("count", &p.selected.len().to_string()),
                    ],
                ),
                p.valid(),
            )
        } else {
            (
                "social.invite_to_game_1da866",
                String::new(),
                if row.many {
                    let csv = row.choice.as_deref().unwrap_or_default();
                    self.lang.t_values(
                        if csv.len() > 8192 {
                            "native.invite_overflow"
                        } else {
                            "native.invite_count"
                        },
                        &[("count", &csv.split_terminator(',').count().to_string())],
                    )
                } else {
                    self.lang.t("ui.friends_bd104d1")
                },
                row.choice.as_ref().is_some_and(|csv| {
                    csv.len() <= 8192 && csv.split(',').all(|id| names.contains_key(id))
                }),
            )
        };
        if people.is_empty() {
            prompt = self.lang.t(if players.is_some() {
                "native.no_players_to_display_c57dee89e1"
            } else if self.runtime_invites.friends_request.is_some() {
                "ui.loading_ba3bbbe"
            } else if self.runtime_invites.failed {
                FAILURE
            } else if !row.query.is_empty() {
                "native.no_matching_friends_20823a67bc"
            } else {
                "native.no_friends_available_to_invite_83bc1c7439"
            });
        }
        Some(GameDialog {
            id: row.id.clone(),
            heading: self.lang.t(heading),
            prompt,
            subtitle,
            people,
            search: self.lang.t(if players.is_some() {
                "native.search_players_676cd67146"
            } else {
                "social.party_search_friends"
            }),
            confirm: self.lang.t("native.picker_confirm"),
            enabled: self.runtime_invites.pending.is_none(),
            valid,
        })
    }

    pub(in super::super) fn dialog_query(&mut self, id: &str, query: String) {
        if let Some(row) = self
            .runtime_invites
            .rows
            .iter_mut()
            .find(|r| r.choosing())
            .filter(|r| r.id == id)
        {
            row.query = query;
        }
    }

    pub(in super::super) fn dialog_action(&mut self, ui: &App, wire: &Wire, id: &str, action: i32) {
        if !self.runtime_request_can_act(id) {
            return;
        }
        let row = self
            .runtime_invites
            .rows
            .iter_mut()
            .find(|r| r.id == id)
            .unwrap();
        if let Some(p) = row.players.as_mut() {
            let selection = match action {
                -1 => Value::Null,
                -2 if p.valid() => json!(p.selected.join(",")),
                i if i >= 0 => {
                    let Some(key) = p.allowed.get(i as usize) else {
                        return;
                    };
                    if let Some(pos) = p.selected.iter().position(|k| k == key) {
                        p.selected.remove(pos);
                    } else if p.max == 1 {
                        p.selected = vec![key.clone()];
                    } else if p.selected.len() < p.max {
                        p.selected.push(key.clone());
                    }
                    return;
                }
                _ => return,
            };
            if !self.implemented(PLAYERS) {
                return;
            }
            let owner = self.runtime_invites.owner.as_ref().unwrap();
            let args = vec![
                json!(owner.operation),
                json!(owner.player),
                json!(id),
                selection,
            ];
            match self.send(ui, wire, PLAYERS, args, LABEL) {
                Ok(request) => {
                    self.runtime_invites.pending = Some((request, id.into(), "finished"))
                }
                Err(_) => self.runtime_invites.failed = true,
            }
        } else if action == -1 || action == -2 {
            self.submit_runtime_choice(ui, wire, id, action == -2);
        } else if row.many {
            let mut selected: Vec<String> = row
                .choice
                .as_deref()
                .unwrap_or_default()
                .split_terminator(',')
                .map(str::to_owned)
                .collect();
            let Some((key, _)) = self.recipient_options().into_iter().nth(action as usize) else {
                return;
            };
            if let Some(i) = selected.iter().position(|k| k == &key) {
                selected.remove(i);
            } else {
                selected.push(key);
            }
            let row = self
                .runtime_invites
                .rows
                .iter_mut()
                .find(|r| r.id == id)
                .unwrap();
            row.choice = (!selected.is_empty()).then(|| selected.join(","));
        } else if let Some((key, _)) = self.recipient_options().get(action as usize) {
            self.stage_runtime_choice(ui, id, key, false);
        }
    }
}
