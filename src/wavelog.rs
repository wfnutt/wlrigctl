use crate::flrig;
use log::{debug, info};
use reqwest::{Client, Error, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

// settings from .toml file
#[derive(Debug, Deserialize, Clone)]
pub struct WavelogSettings {
    /// Where to report the rig's state: Wavelog's `/api/radio`.  The other
    /// Wavelog addresses we need are worked out from it; see `qso_url` and
    /// `cat::allowed_origin`.
    pub url: String,
    pub key: String,
    pub identifier: String,
    pub station_profile_id: u32,
    pub interval: u64,
    /// URL of this daemon's CAT HTTP server.  When set, it is included in every
    /// live-radio POST so Wavelog can auto-register the CAT callback and show a
    /// "QSY" button in the bandmap without any manual configuration.
    pub cat_url: Option<String>,
}

impl WavelogSettings {
    /// Where to send QSOs: `/api/qso`, next door to `/api/radio`.
    pub fn qso_url(&self) -> Result<String, String> {
        match self.url.strip_suffix("/radio") {
            Some(api) if api.ends_with("/api") => Ok(format!("{api}/qso")),
            _ => Err(format!(
                "url in [wavelog]: {:?} must end with /api/radio",
                self.url
            )),
        }
    }
}

#[derive(Serialize, Clone)]
pub struct RadioData {
    pub key: String,
    pub radio: String,
    pub frequency: String,
    pub mode: String,
    pub power: String,
    /// Omitted from JSON when absent so existing Wavelog installs that don't
    /// know about the field are not confused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cat_url: Option<String>,
}

async fn upload_live_radio_data(
    client: &Client,
    settings: &WavelogSettings,
    radio_data: &RadioData,
) -> Result<(), Error> {
    client.post(&settings.url).json(radio_data).send().await?;

    Ok(())
}

// How much of Wavelog's reply to quote when it refuses a QSO.
const MAX_REASON_CHARS: usize = 200;

/// Send a QSO to Wavelog.  An error means that it may not be in the log.
pub async fn upload_wsjtx_qso_data(
    client: &Client,
    settings: &WavelogSettings,
    adif_text: String,
) -> Result<(), String> {
    let qso_data: Value = json!({
        "key": &settings.key,
        "station_profile_id": settings.station_profile_id,
        "type": "adif",
        "string": adif_text
    });

    let qso_url = settings.qso_url()?;
    let response = client
        .post(&qso_url)
        .json(&qso_data)
        .send()
        .await
        .map_err(|e| e.to_string())?;

    // 201 is Wavelog's only reply that means the QSO is in the log.
    let status = response.status();
    if status == StatusCode::CREATED {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    let reason: String = body.chars().take(MAX_REASON_CHARS).collect();
    Err(format!("{qso_url} answered {status}: {reason}"))
}

pub fn wavelog_thread(
    settings: WavelogSettings,
    rig_poll: Arc<flrig::FLRig>,
    token: CancellationToken,
    ws_tx: watch::Sender<Option<Arc<RadioData>>>,
) {
    let mut radio_data_current = RadioData {
        key: settings.key.clone(),
        radio: settings.identifier.clone(),
        frequency: String::from(""),
        mode: String::from(""),
        power: String::from("0"),
        cat_url: settings.cat_url.clone(),
    };

    tokio::task::spawn(async move {
        let client = Client::new();
        loop {
            match rig_poll.get_radio_data().await {
                Ok(Some(radio_data_new)) => {
                    if radio_data_current.frequency != radio_data_new.frequency
                        || radio_data_current.mode != radio_data_new.mode
                        || radio_data_current.power != radio_data_new.power
                    {
                        radio_data_current.frequency = radio_data_new.frequency;
                        radio_data_current.mode = radio_data_new.mode;
                        radio_data_current.power = radio_data_new.power;

                        if let Err(e) =
                            upload_live_radio_data(&client, &settings, &radio_data_current).await
                        {
                            debug!("Wavelog upload failed (may be transient): {e}");
                        }
                        // Publish new state to WebSocket clients via watch channel.
                        let _ = ws_tx.send(Some(Arc::new(radio_data_current.clone())));
                    }
                }
                Ok(None) => {} // FLRig reports nothing changed; skip this cycle
                Err(e) => info!("Got err:{:#?}", e),
            }

            tokio::select! {
                _ = token.cancelled() => {
                    info!("wavelog thread shutting down");
                    return;
                }
                _ = tokio::time::sleep(Duration::from_millis(settings.interval)) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::TestServer;

    fn settings_with_url(url: &str) -> WavelogSettings {
        WavelogSettings {
            url: url.to_string(),
            key: "secret".to_string(),
            identifier: "test-rig".to_string(),
            station_profile_id: 1,
            interval: 1000,
            cat_url: None,
        }
    }

    async fn upload_qso(server: &TestServer) -> Result<(), String> {
        let url = format!("http://127.0.0.1:{}/index.php/api/radio", server.port);
        let adif = "<call:5>M7CLG<eor>".to_string();
        upload_wsjtx_qso_data(&Client::new(), &settings_with_url(&url), adif).await
    }

    #[test]
    fn qso_url_is_derived_from_url() {
        for (url, expected) in [
            (
                "http://localhost/index.php/api/radio",
                "http://localhost/index.php/api/qso",
            ),
            (
                "https://log.example.org:8086/wavelog/index.php/api/radio",
                "https://log.example.org:8086/wavelog/index.php/api/qso",
            ),
            // Only the end changes, even if "radio" appears elsewhere.
            (
                "http://radio/api/radio/api/radio",
                "http://radio/api/radio/api/qso",
            ),
        ] {
            assert_eq!(settings_with_url(url).qso_url().as_deref(), Ok(expected));
        }
    }

    #[test]
    fn qso_url_rejects_url_without_api_radio_ending() {
        for url in [
            "",
            "http://localhost",
            "http://localhost/index.php/api/radio/",
            "http://localhost/index.php/api/radios",
            "http://localhost/index.php/api/qso",
            "http://localhost/index.php/radio",
        ] {
            let err = settings_with_url(url).qso_url().unwrap_err();
            assert!(err.contains("must end with /api/radio"), "{err}");
        }
    }

    #[tokio::test]
    async fn accepted_qso_is_ok() {
        let server = TestServer::start(|_| (StatusCode::CREATED, String::new())).await;
        assert_eq!(upload_qso(&server).await, Ok(()));

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/index.php/api/qso");
        assert!(requests[0].body.contains("<call:5>M7CLG<eor>"));
    }

    #[tokio::test]
    async fn refused_qso_is_an_error_giving_the_reason() {
        // Wavelog answers 200 to a request it cannot read, so 200 is a refusal.
        for reply in [
            |_: &str| (StatusCode::OK, "wrong JSON".to_string()),
            |_: &str| (StatusCode::BAD_REQUEST, "bad band".to_string()),
            |_: &str| (StatusCode::UNAUTHORIZED, "wrong api key".to_string()),
            |_: &str| (StatusCode::NOT_FOUND, "not found".to_string()),
        ] {
            let (status, reason) = reply("");
            let server = TestServer::start(reply).await;
            let err = upload_qso(&server).await.unwrap_err();
            assert!(err.contains(status.as_str()), "{err}");
            assert!(err.contains(&reason), "{err}");
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[tokio::test]
    async fn long_reason_is_shortened() {
        // A web server's error page can be long, and need not be plain ASCII.
        let server = TestServer::start(|_| (StatusCode::NOT_FOUND, "é".repeat(5000))).await;
        let err = upload_qso(&server).await.unwrap_err();
        assert_eq!(err.matches('é').count(), MAX_REASON_CHARS);
    }

    #[tokio::test]
    async fn unreachable_wavelog_is_an_error() {
        // Nothing listens on port 1.
        let settings = settings_with_url("http://127.0.0.1:1/index.php/api/radio");
        let result = upload_wsjtx_qso_data(&Client::new(), &settings, String::new()).await;
        assert!(result.is_err());
    }
}
