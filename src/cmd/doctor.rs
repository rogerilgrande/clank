//! `clank doctor`: print the resolved configuration for troubleshooting.
//!
//! The API key is only ever reported as present or absent; the secret itself never
//! reaches stdout, the log, or the JSON twin.

use anyhow::Result;

use crate::config::Config;
use crate::tracing_init;
use crate::ui;

/// Print the resolved configuration: text by default, or a single JSON object with
/// `--json`.
#[tracing::instrument(skip(config))]
pub async fn run(config: &Config, json: bool) -> Result<()> {
    let log_path = tracing_init::log_path(&config.state_dir)?;
    let api_key_present = config.api_key.is_some();

    if json {
        let report = serde_json::json!({
            "state_dir": config.state_dir.display().to_string(),
            "base_url": config.base_url,
            "model": config.model,
            "max_tokens": config.max_tokens,
            "log_path": log_path.display().to_string(),
            "api_key_present": api_key_present,
        });
        ui::json(&report);
    } else {
        ui::out(&format!("state dir:   {}", config.state_dir.display()));
        ui::out(&format!("base url:    {}", config.base_url));
        ui::out(&format!("model:       {}", config.model));
        ui::out(&format!("max tokens:  {}", config.max_tokens));
        ui::out(&format!("log path:    {}", log_path.display()));
        ui::out(&format!(
            "api key:     {}",
            if api_key_present { "present" } else { "absent" }
        ));
    }

    Ok(())
}
