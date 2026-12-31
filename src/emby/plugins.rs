//! The server's companion plugins: which the app knows, what each of them
//! offers this user, and the question that finds out. The UI follows the
//! [`Capability`], never the plugin.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tracing::debug;

use super::EmbyClient;

/// A question about a plugin takes no longer.
const INFO_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    Messages,
    Reports,
    Requests,
    Announcements,
}

/// A capability this app can use, up to the newest version it understands.
#[derive(Debug)]
struct KnownCapability {
    name: &'static str,
    capability: Capability,
    max_version: u32,
}

#[derive(Debug)]
pub struct KnownPlugin {
    pub name: &'static str,
    capabilities: &'static [KnownCapability],
}

/// Adding a server plugin = one entry here, its `Capability` variants and
/// their UI.
pub const PLUGINS: &[KnownPlugin] = &[KnownPlugin {
    name: "companion",
    capabilities: &[
        KnownCapability {
            name: "messages",
            capability: Capability::Messages,
            max_version: 1,
        },
        KnownCapability {
            name: "reports",
            capability: Capability::Reports,
            max_version: 1,
        },
        KnownCapability {
            name: "requests",
            capability: Capability::Requests,
            max_version: 1,
        },
        KnownCapability {
            name: "announcements",
            capability: Capability::Announcements,
            max_version: 1,
        },
    ],
}];

/// What asking a plugin about itself told us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Installed(Info),
    Absent,
    /// No usable answer: what was known still holds.
    Unknown,
}

/// A plugin's `/Info`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Info {
    pub plugin: String,
    pub version: String,
    pub is_admin: bool,
    #[serde(deserialize_with = "readable_versions")]
    pub capabilities: BTreeMap<String, u32>,
}

/// Entry by entry, so one unreadable version doesn't lose the others.
fn readable_versions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, u32>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    let entries = value.as_object().into_iter().flatten();
    Ok(entries
        .filter_map(|(name, version)| {
            let version = u32::try_from(version.as_u64()?).ok()?;
            Some((name.clone(), version))
        })
        .collect())
}

/// What the installed plugins offer this user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Features {
    /// Per plugin name.
    installed: BTreeMap<&'static str, Info>,
}

impl Features {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "asked once the companion UI exists")
    )]
    pub fn has(&self, capability: Capability) -> bool {
        self.version(capability).is_some()
    }

    /// The version in use, if the server offers one the app understands.
    pub fn version(&self, capability: Capability) -> Option<u32> {
        let (plugin, known) = serving(capability)?;
        let version = *self
            .installed
            .get(plugin.name)?
            .capabilities
            .get(known.name)?;
        (1..=known.max_version)
            .contains(&version)
            .then_some(version)
    }

    /// Whether the plugin that serves `capability` treats this user as an
    /// admin.
    pub fn is_admin(&self, capability: Capability) -> bool {
        serving(capability)
            .and_then(|(plugin, _)| self.installed.get(plugin.name))
            .is_some_and(|info| info.is_admin)
    }

    /// True when something the UI shows changed.
    pub fn apply(&mut self, plugin: &KnownPlugin, answer: Answer) -> bool {
        let before = self.shown(plugin);
        match answer {
            Answer::Installed(info) => {
                self.installed.insert(plugin.name, info);
            }
            Answer::Absent => {
                self.installed.remove(plugin.name);
            }
            Answer::Unknown => {}
        }
        self.shown(plugin) != before
    }

    fn shown(&self, plugin: &KnownPlugin) -> Vec<(Option<u32>, bool)> {
        plugin
            .capabilities
            .iter()
            .map(|known| {
                let capability = known.capability;
                (self.version(capability), self.is_admin(capability))
            })
            .collect()
    }
}

/// The plugin that serves `capability`, and its entry for it.
fn serving(capability: Capability) -> Option<(&'static KnownPlugin, &'static KnownCapability)> {
    PLUGINS.iter().find_map(|plugin| {
        let known = plugin
            .capabilities
            .iter()
            .find(|known| known.capability == capability)?;
        Some((plugin, known))
    })
}

impl EmbyClient {
    /// What `plugin` says about itself for the signed-in user.
    pub async fn plugin_info(&self, plugin: &str) -> Answer {
        self.ask_plugin(plugin).await.unwrap_or_else(|error| {
            debug!("asking plugin {plugin}: {error:#}");
            Answer::Unknown
        })
    }

    async fn ask_plugin(&self, plugin: &str) -> Result<Answer> {
        let response = self
            .http
            .get(self.url(&format!("/emby/EmbyClientPlus/{plugin}/Info")))
            .headers(self.headers()?)
            .timeout(INFO_TIMEOUT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(Answer::Absent),
            StatusCode::OK => {
                let info = response.json().await.map_err(reqwest::Error::without_url)?;
                Ok(Answer::Installed(info))
            }
            status => bail!("status {status}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn info(is_admin: bool, capabilities: &[(&str, u32)]) -> Info {
        Info {
            plugin: "companion".to_string(),
            version: "1.0.0".to_string(),
            is_admin,
            capabilities: capabilities
                .iter()
                .map(|&(name, version)| (name.to_string(), version))
                .collect(),
        }
    }

    fn installed(is_admin: bool, capabilities: &[(&str, u32)]) -> Answer {
        Answer::Installed(info(is_admin, capabilities))
    }

    /// One request to a server that replies with `status` and `body`.
    async fn answer_to(status: &'static str, body: &'static str) -> Answer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.expect("read");
                assert!(read > 0, "request cut short");
                request.extend_from_slice(&buffer[..read]);
            }
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.expect("write");
            String::from_utf8_lossy(&request).into_owned()
        });
        let client = EmbyClient::new(format!("http://{address}"), "device").with_token("token");
        let answer = client.plugin_info("companion").await;
        let request = server.await.expect("server");
        assert!(
            request.starts_with("GET /emby/EmbyClientPlus/companion/Info HTTP/1.1\r\n"),
            "{request}"
        );
        answer
    }

    #[tokio::test]
    async fn answers_by_status_and_body() {
        const BODY: &str = r#"{"Plugin":"companion","Version":"1.0.0","IsAdmin":false,
            "Capabilities":{"messages":1,"reports":1},"Later":true}"#;
        let cases = [
            (
                "200 OK",
                BODY,
                installed(false, &[("messages", 1), ("reports", 1)]),
            ),
            (
                "200 OK",
                r#"{"Plugin":"companion","Version":"1.0.0","Capabilities":
                    {"messages":"1","reports":-1,"requests":4294967296,"announcements":2}}"#,
                installed(false, &[("announcements", 2)]),
            ),
            ("404 Not Found", "nope", Answer::Absent),
            ("401 Unauthorized", BODY, Answer::Unknown),
            ("503 Service Unavailable", "", Answer::Unknown),
            ("204 No Content", "", Answer::Unknown),
            (
                "200 OK",
                "<html>Sign in to the network</html>",
                Answer::Unknown,
            ),
        ];
        for (status, body, want) in cases {
            assert_eq!(answer_to(status, body).await, want, "{status}: {body}");
        }
    }

    #[tokio::test]
    async fn no_server_is_unknown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        let client = EmbyClient::new(format!("http://{address}"), "device");
        assert_eq!(client.plugin_info("companion").await, Answer::Unknown);
    }

    #[test]
    fn applying_answers() {
        use Capability::{Announcements, Messages, Reports, Requests};
        let all = [Messages, Reports, Requests, Announcements];
        // In order: (answer, changed, available, admin).
        let cases: [(Answer, bool, &[Capability], bool); 12] = [
            (Answer::Unknown, false, &[], false),
            (Answer::Absent, false, &[], false),
            (
                installed(false, &[("messages", 1), ("reports", 1)]),
                true,
                &[Messages, Reports],
                false,
            ),
            (Answer::Unknown, false, &[Messages, Reports], false),
            (
                installed(false, &[("messages", 1), ("reports", 1), ("polls", 1)]),
                false,
                &[Messages, Reports],
                false,
            ),
            (
                installed(true, &[("messages", 1), ("reports", 1)]),
                true,
                &[Messages, Reports],
                true,
            ),
            (
                installed(true, &[("messages", 0), ("reports", 2), ("requests", 1)]),
                true,
                &[Requests],
                true,
            ),
            (
                installed(true, &[("announcements", 1)]),
                true,
                &[Announcements],
                true,
            ),
            (Answer::Absent, true, &[], false),
            (installed(false, &[]), false, &[], false),
            (installed(false, &[("messages", 2)]), false, &[], false),
            (Answer::Absent, false, &[], false),
        ];
        let plugin = &PLUGINS[0];
        let mut features = Features::default();
        for (step, (answer, changed, available, admin)) in cases.into_iter().enumerate() {
            assert_eq!(features.apply(plugin, answer), changed, "step {step}");
            for capability in all {
                let has = available.contains(&capability);
                assert_eq!(features.has(capability), has, "step {step}: {capability:?}");
                assert_eq!(
                    features.version(capability),
                    has.then_some(1),
                    "step {step}: {capability:?}"
                );
                assert_eq!(features.is_admin(capability), admin, "step {step}");
            }
        }
    }
}
