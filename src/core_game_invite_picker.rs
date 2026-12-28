//! Runtime-requested recipient selection. The launcher never sends this invite.
use super::{valid_id, ABORT, INVALID, OK, PENDING};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const MAX_REQUESTS: usize = 16;
const CHOICE_WINDOW: Duration = Duration::from_secs(180);
const RESULT_WINDOW: Duration = Duration::from_secs(10);

enum Phase {
    Choosing,
    Selected { recipient: String, handed_off: bool },
    Sent,
    Failed,
    Cancelled,
}
impl Phase {
    fn name(&self) -> &'static str {
        match self {
            Self::Choosing => "choosing",
            Self::Selected { .. } => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    fn pending(&self) -> bool {
        matches!(self, Self::Choosing | Self::Selected { .. })
    }
}

struct Request {
    id: String,
    many: bool,
    batch: bool,
    counts: Option<(usize, usize, usize)>,
    phase: Phase,
    deadline: Instant,
}
impl Request {
    fn settle(&mut self, phase: Phase, now: Instant) {
        self.phase = phase;
        self.deadline = now + RESULT_WINDOW;
    }
}

// XGameUiShowPlayerPickerAsync returns IDs, never an invitation or a send.
// Keep its phases and result channel separate, sharing only the ID namespace.
struct Players {
    id: String,
    prompt: String,
    min: usize,
    max: usize,
    allowed: Vec<String>,
    initial: Vec<String>,
    result: Option<Option<String>>,
    deadline: Instant,
}

fn ids(csv: &str) -> Option<Vec<String>> {
    if csv.is_empty() {
        return Some(Vec::new());
    }
    if csv.len() > 8192 {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    csv.split(',')
        .map(|s| {
            (crate::core_social::xuid(s) && !s.starts_with('0') && seen.insert(s))
                .then(|| s.to_owned())
        })
        .collect()
}

impl Players {
    fn parse(args: &[&str], now: Instant) -> Option<Self> {
        let [id, prompt, min, max, allowed, initial] = args else {
            return None;
        };
        let min = super::decimal::<u32>(min, 10)? as usize;
        let max = super::decimal::<u32>(max, 10)? as usize;
        let allowed = ids(allowed)?;
        let initial = ids(initial)?;
        if !valid_id(id)
            || prompt.len() > 8192
            || prompt
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
            || allowed.is_empty()
            || max == 0
            || min > max
            || min > allowed.len()
            || initial.len() > max
            || !initial.iter().all(|s| allowed.contains(s))
        {
            return None;
        }
        Some(Self {
            id: id.to_ascii_lowercase(),
            prompt: prompt.to_string(),
            min,
            max: max.min(allowed.len()),
            allowed,
            initial,
            result: None,
            deadline: now + CHOICE_WINDOW,
        })
    }
}

#[derive(Default)]
pub(super) struct Picker(Vec<Request>, Vec<Players>);
impl Picker {
    pub(super) fn pending(&self, now: Instant) -> bool {
        self.0
            .iter()
            .any(|row| row.phase.pending() && now < row.deadline)
            || self
                .1
                .iter()
                .any(|row| row.result.is_none() && now < row.deadline)
    }

    pub(super) fn prune(&mut self, now: Instant) {
        self.1.retain_mut(|row| {
            if row.deadline <= now && row.result.is_none() {
                row.result = Some(None);
                row.deadline += RESULT_WINDOW;
            }
            row.deadline > now
        });
        self.0.retain_mut(|row| {
            if row.deadline > now {
                return true;
            }
            if row.phase.pending() {
                let uncertain = row.many
                    && matches!(
                        row.phase,
                        Phase::Selected {
                            handed_off: true,
                            ..
                        }
                    );
                row.settle(
                    if uncertain {
                        Phase::Failed
                    } else {
                        Phase::Cancelled
                    },
                    row.deadline,
                );
                return row.deadline > now;
            }
            false
        });
    }
    pub(super) fn revoke(&mut self) {
        self.0.clear();
        self.1.clear();
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|row| row.id.eq_ignore_ascii_case(id))
            || self.1.iter().any(|row| row.id.eq_ignore_ascii_case(id))
    }

    pub(super) fn finish_players(&mut self, id: &str, csv: Option<&str>, now: Instant) -> bool {
        let Some(row) = self
            .1
            .iter_mut()
            .find(|r| r.id.eq_ignore_ascii_case(id) && r.result.is_none() && now < r.deadline)
        else {
            return false;
        };
        if let Some(csv) = csv {
            let Some(chosen) = ids(csv) else { return false };
            if !(row.min..=row.max).contains(&chosen.len())
                || !chosen.iter().all(|s| row.allowed.contains(s))
            {
                return false;
            }
        }
        row.result = Some(csv.map(str::to_owned));
        row.deadline = (now + RESULT_WINDOW).min(row.deadline);
        true
    }

    pub(super) fn poll_players(&mut self, id: &str, cancel: bool) -> (u32, Vec<String>) {
        let Some(i) = self
            .1
            .iter()
            .position(|row| row.id.eq_ignore_ascii_case(id))
        else {
            return (INVALID, vec![]);
        };
        if cancel {
            self.1.remove(i);
            return (OK, vec![]);
        }
        if self.1[i].result.is_none() {
            return (PENDING, vec![]);
        }
        match self.1.remove(i).result {
            Some(Some(csv)) => (OK, vec![csv]),
            _ => (ABORT, vec![]),
        }
    }

    fn row(&mut self, id: &str) -> Option<&mut Request> {
        self.0
            .iter_mut()
            .find(|row| row.id.eq_ignore_ascii_case(id))
    }

    pub(super) fn present(&mut self, operation: &str, args: &[&str], now: Instant) -> bool {
        if self.0.len() + self.1.len() >= MAX_REQUESTS {
            return false;
        }
        if operation == "present-players-v1" {
            let Some(row) = Players::parse(args, now) else {
                return false;
            };
            if self.contains(&row.id) {
                return false;
            }
            self.1.push(row);
            return true;
        }
        let id = match (operation, args) {
            ("present-activity" | "present-activity-many-v1", [id]) => id,
            ("present" | "present-many-v1", [id, scid, template, session, a, b])
                if valid_id(scid)
                    && !template.is_empty()
                    && template.encode_utf16().count() <= 100
                    && !session.is_empty()
                    && session.encode_utf16().count() <= 100
                    && [template, session, a, b].iter().all(|text| {
                        text.encode_utf16().count() <= 1024
                            && !text.bytes().any(|b| b < b' ' || b == 0x7f)
                    }) =>
            {
                id
            }
            _ => return false,
        };
        if !valid_id(id) || self.contains(id) {
            return false;
        }
        // Session namespace fields are validated only to recognize the runtime
        // contract. They are never kept or forwarded to the UI.
        self.0.push(Request {
            id: id.to_ascii_lowercase(),
            many: operation.ends_with("-many-v1"),
            batch: operation == "present-activity-many-v1",
            counts: None,
            phase: Phase::Choosing,
            deadline: now + CHOICE_WINDOW,
        });
        true
    }

    pub(super) fn choose(&mut self, id: &str, recipient: &str, player: &str) -> bool {
        let Some(chosen) = ids(recipient) else {
            return false;
        };
        if chosen.is_empty() || chosen.iter().any(|id| id == player) {
            return false;
        }
        let Some(row) = self
            .row(id)
            .filter(|row| matches!(row.phase, Phase::Choosing) && (row.many || chosen.len() == 1))
        else {
            return false;
        };
        row.phase = Phase::Selected {
            recipient: recipient.into(),
            handed_off: false,
        };
        true
    }

    pub(super) fn selection(&mut self, id: &str) -> (u32, Vec<String>) {
        self.poll(id, false, Instant::now())
    }

    pub(super) fn poll(&mut self, id: &str, many: bool, now: Instant) -> (u32, Vec<String>) {
        let Some(row) = self.row(id).filter(|r| r.many == many) else {
            return (INVALID, Vec::new());
        };
        match &mut row.phase {
            Phase::Choosing => (PENDING, Vec::new()),
            Phase::Selected {
                recipient,
                handed_off,
            } => {
                if many {
                    if *handed_off {
                        return (ABORT, vec![]);
                    }
                    row.deadline = now + CHOICE_WINDOW;
                }
                *handed_off = true;
                // Polls for the same request may read only the same recipient.
                // The runtime owns the actual send and reports its result.
                (OK, vec![recipient.clone()])
            }
            _ => (ABORT, Vec::new()),
        }
    }

    pub(super) fn complete_many(
        &mut self,
        id: &str,
        result: u32,
        accepted: usize,
        attempted: usize,
        now: Instant,
    ) -> bool {
        let Some(row) = self.row(id).filter(|r| r.many) else {
            return false;
        };
        let Phase::Selected {
            recipient,
            handed_off: true,
        } = &row.phase
        else {
            return false;
        };
        let total = recipient.split(',').count();
        if accepted > attempted
            || attempted > total
            || (result == OK) != (accepted == total)
            || (result != OK && result & 0x80000000 == 0)
            || result == PENDING
            || row.batch
                && (attempted != 0 && attempted != total || accepted != 0 && accepted != total)
        {
            return false;
        }
        row.counts = Some((accepted, attempted, total));
        row.settle(
            if result == OK {
                Phase::Sent
            } else {
                Phase::Failed
            },
            now,
        );
        true
    }

    pub(super) fn complete(&mut self, id: &str, result: u32, now: Instant) -> bool {
        let Some(row) = self.row(id).filter(|row| {
            !row.many && {
                matches!(
                    row.phase,
                    Phase::Selected {
                        handed_off: true,
                        ..
                    }
                )
            }
        }) else {
            return false;
        };
        row.settle(
            if result == OK {
                Phase::Sent
            } else {
                Phase::Failed
            },
            now,
        );
        true
    }

    pub(super) fn runtime_cancel(&mut self, id: &str, many: bool, now: Instant) -> bool {
        if !self.row(id).is_some_and(|r| {
            r.many == many
                && !(many
                    && matches!(
                        r.phase,
                        Phase::Selected {
                            handed_off: true,
                            ..
                        }
                    ))
        }) {
            return false;
        }
        self.cancel(id, true, now)
    }
    pub(super) fn cancel(&mut self, id: &str, runtime: bool, now: Instant) -> bool {
        let Some(row) = self.row(id) else {
            return false;
        };
        if matches!(row.phase, Phase::Choosing)
            || runtime && matches!(row.phase, Phase::Selected { .. })
        {
            row.settle(Phase::Cancelled, now);
            return true;
        }
        runtime && matches!(row.phase, Phase::Cancelled)
    }

    pub(super) fn project(&self) -> Vec<Value> {
        self.0
            .iter()
            .map(|row| {
                let mut out = json!({"id":row.id,"phase":row.phase.name()});
                if row.many {
                    out["many"] = json!(true);
                }
                if let Some((accepted, attempted, total)) = row.counts {
                    out["accepted"] = json!(accepted);
                    out["attempted"] = json!(attempted);
                    out["total"] = json!(total);
                }
                out
            })
            .chain(self.1.iter().filter(|row| row.result.is_none()).map(|r| {
                json!({
                    "id":r.id,"phase":"players","prompt":r.prompt,"min":r.min,"max":r.max,
                    "allowed":r.allowed,"initial":r.initial
                })
            }))
            .collect()
    }
}
