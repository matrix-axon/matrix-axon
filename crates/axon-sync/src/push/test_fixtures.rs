use super::direct::ProviderOutcome;

pub(super) fn delivery_fixtures() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/mobile-push-delivery.json"
    ))
    .unwrap()
}

#[derive(serde::Deserialize)]
pub(super) struct ResponseFixture {
    pub(super) name: String,
    pub(super) provider: String,
    pub(super) status: u16,
    pub(super) body: String,
    outcome: String,
    timestamp_ms: Option<i64>,
    pub(super) registration_updated_ms: Option<i64>,
    pub(super) delete_registration: bool,
}

impl ResponseFixture {
    pub(super) fn expected_outcome(&self) -> ProviderOutcome {
        match self.outcome.as_str() {
            "sent" => ProviderOutcome::Sent,
            "invalid_token" => ProviderOutcome::InvalidToken,
            "apns_unregistered" => ProviderOutcome::ApnsUnregistered {
                timestamp_ms: self.timestamp_ms,
            },
            "failed" => ProviderOutcome::Failed,
            other => panic!("unknown fixture outcome {other}"),
        }
    }
}

pub(super) fn response_fixtures() -> Vec<ResponseFixture> {
    serde_json::from_value(delivery_fixtures()["responses"].take()).unwrap()
}
