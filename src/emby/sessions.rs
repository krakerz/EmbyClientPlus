use anyhow::Result;

use super::EmbyClient;
use super::models::{ProgressRequest, StoppedRequest};

impl EmbyClient {
    /// Tells the server this session shows messages. Without it the
    /// dashboard hides its "send message" button. No remote control.
    pub async fn announce_capabilities(&self) -> Result<()> {
        self.post_empty(
            "/emby/Sessions/Capabilities/Full",
            &serde_json::json!({
                "PlayableMediaTypes": [],
                "SupportedCommands": ["DisplayMessage"],
                "SupportsMediaControl": false,
            }),
        )
        .await
    }

    pub async fn report_playing(&self, request: &ProgressRequest) -> Result<()> {
        self.post_empty("/emby/Sessions/Playing", request).await
    }

    pub async fn report_progress(&self, request: &ProgressRequest) -> Result<()> {
        self.post_empty("/emby/Sessions/Playing/Progress", request)
            .await
    }

    pub async fn report_stopped(&self, request: &StoppedRequest) -> Result<()> {
        self.post_empty("/emby/Sessions/Playing/Stopped", request)
            .await
    }
}
