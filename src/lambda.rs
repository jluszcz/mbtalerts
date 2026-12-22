use jluszcz_rust_utils::cache::CacheMode;
use jluszcz_rust_utils::lambda;
use lambda_runtime::LambdaEvent;
use mbtalerts::APP_NAME;
use mbtalerts::calendar::{CalendarClient, sync_alerts};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    // Shared across invocations so the service account key is read from SSM
    // once per container rather than on every run.
    lambda::run_with_state(
        APP_NAME,
        module_path!(),
        false,
        CalendarClient::from_env,
        handler,
    )
    .await
}

async fn handler(
    calendar: &CalendarClient,
    _event: LambdaEvent<Value>,
) -> Result<Value, lambda_runtime::Error> {
    let alerts = mbtalerts::alerts(CacheMode::Disabled).await?;
    sync_alerts(&alerts, calendar).await?;

    Ok(json!({}))
}
