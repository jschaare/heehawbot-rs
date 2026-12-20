use std::time::Duration;

use tokio::time::timeout;

use crate::{CommandResult, Context, components::embed::truncate};

const UPDATE_TIMEOUT: Duration = Duration::from_secs(120);
/// Discord allows 2000 characters per message
const OUTPUT_LIMIT: usize = 1800;

#[poise::command(slash_command, prefix_command, owners_only, ephemeral)]
pub async fn updateplayer(ctx: Context<'_>) -> CommandResult {
    ctx.defer_ephemeral().await?;
    let update = tokio::process::Command::new("yt-dlp")
        .arg("-U")
        .kill_on_drop(true)
        .output();
    let msg = match timeout(UPDATE_TIMEOUT, update).await {
        Ok(Ok(out)) => {
            let output = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let status = if out.status.success() {
                "yt-dlp update finished".to_string()
            } else {
                format!("yt-dlp update failed ({})", out.status)
            };
            format!("{status}\n```\n{}\n```", truncate(&output, OUTPUT_LIMIT))
        }
        Ok(Err(err)) => format!("Failed to run yt-dlp: {err}"),
        Err(_) => "yt-dlp update timed out".to_string(),
    };
    ctx.say(msg).await?;

    Ok(())
}
