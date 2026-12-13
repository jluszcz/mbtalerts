use jluszcz_rust_utils::cache::CacheMode;
use jluszcz_rust_utils::lambda;
use lambda_runtime::LambdaEvent;
use mbtalerts::APP_NAME;
use mbtalerts::calendar::{CalendarClient, sync_alerts};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    // Built on first use, not here: `lambda::run` installs the TLS provider
    // the clients need. Kept across invocations so the service account key is
    // read from SSM once per container rather than on every run.
    let calendar = OnceCell::new();

    lambda::run(APP_NAME, module_path!(), false, |event| {
        handler(&calendar, event)
    })
    .await
}

async fn handler(
    calendar: &OnceCell<CalendarClient>,
    _event: LambdaEvent<Value>,
) -> Result<Value, lambda_runtime::Error> {
    let alerts = mbtalerts::alerts(CacheMode::Disabled).await?;

    let calendar = calendar.get_or_try_init(CalendarClient::from_env).await?;
    sync_alerts(&alerts, calendar).await?;

    Ok(json!({}))
}
