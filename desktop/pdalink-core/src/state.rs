use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    #[default]
    Pending,
    Ready,
    Failed,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ConnectionState {
    pub link: CheckState,
    pub proxy: CheckState,
    pub https: CheckState,
    pub upstream: CheckState,
    pub last_error: Option<String>,
}

impl ConnectionState {
    pub fn ready(&self) -> bool {
        [self.link, self.proxy, self.https, self.upstream]
            .iter()
            .all(|stage| *stage == CheckState::Ready)
    }

    /// Publish the platform's association/route result. Each new link invalidates old probes.
    pub fn set_link(&mut self, link: CheckState) {
        *self = Self {
            link,
            ..Default::default()
        };
    }

    pub(crate) fn record_failure(&mut self, error: &str, upstream_unreachable: bool) {
        if self.proxy == CheckState::Pending {
            self.proxy = CheckState::Failed;
        } else if upstream_unreachable || self.https == CheckState::Ready {
            self.upstream = CheckState::Failed;
        } else {
            self.https = CheckState::Failed;
        }
        self.last_error = Some(error.to_owned());
    }
}
