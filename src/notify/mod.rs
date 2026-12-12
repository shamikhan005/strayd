use std::{collections::HashMap, path::Path};

use crate::ingest::state::Status;
use anyhow::Result;

pub struct Alert {
    pub session_id: String,
    pub status: Status,
    pub harness: String,
    pub location: String,
}

pub trait Notifier: Send {
    fn send(&self, title: &str, body: &str) -> Result<()>;
}

pub struct Desktop;

impl Notifier for Desktop {
    fn send(&self, title: &str, body: &str) -> Result<()> {
        notify_rust::Notification::new()
            .summary(title)
            .body(body)
            .show()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    }
}

#[derive(Default)]
pub struct Alerts {
    backend: Option<Box<dyn Notifier>>,
    active: HashMap<String, Status>,
}

impl Alerts {
    pub fn new(backend: impl Notifier + 'static) -> Self {
        Self {
            backend: Some(Box::new(backend)),
            ..Self::default()
        }
    }

    // A full snapshot also releases deduplication keys when sessions recover.
    pub fn update(&mut self, alerts: Vec<Alert>, live: bool) {
        let Some(backend) = &self.backend else { return };
        let mut current = HashMap::new();
        for alert in alerts {
            let (title, detail) = match alert.status {
                Status::Waiting => ("strayd: Waiting", "Waiting for a tool or approval"),
                Status::Looping => ("strayd: Looping", "Repeated tool failures"),
                _ => continue,
            };
            let changed = self.active.get(&alert.session_id) != Some(&alert.status);
            if current.insert(alert.session_id, alert.status).is_some() || !live || !changed {
                continue;
            }
            let repo = Path::new(&alert.location)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown repo")
                .replace(char::is_control, " ");
            let body = format!("{} in {:.48} — {detail}", alert.harness, repo);
            if let Err(error) = backend.send(title, &body) {
                tracing::warn!(%error, "Desktop notification failed");
            }
        }
        self.active = current;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Mock(Arc<Mutex<Vec<(String, String)>>>);

    impl Notifier for Mock {
        fn send(&self, title: &str, body: &str) -> Result<()> {
            self.0.lock().unwrap().push((title.into(), body.into()));
            anyhow::bail!("no desktop bus")
        }
    }

    #[test]
    fn silent_catch_up_one_attempt_per_transition_even_on_error() {
        let mock = Mock::default();
        let mut alerts = Alerts::new(mock.clone());
        let snapshot = |status| {
            vec![Alert {
                session_id: "s".into(),
                status,
                harness: "codex".into(),
                location: "repos/demo".into(),
            }]
        };
        alerts.update(snapshot(Status::Waiting), false);
        alerts.update(snapshot(Status::Waiting), true);
        assert!(mock.0.lock().unwrap().is_empty());
        alerts.update(snapshot(Status::Looping), true);
        alerts.update(snapshot(Status::Looping), true);
        alerts.update(vec![], true);
        alerts.update(snapshot(Status::Waiting), true);
        alerts.update(snapshot(Status::Waiting), true);
        let sent = mock.0.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, "strayd: Looping");
        assert_eq!(sent[1].0, "strayd: Waiting");
        assert!(sent[1].1.starts_with("codex in demo — "));
    }
}
