use crate::{CommandResult, Context, components::player::Player};

#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn skip(ctx: Context<'_>) -> CommandResult {
    // Waits for the next song to take over
    ctx.defer_ephemeral().await?;
    let reply = match Player::controlled_by(ctx).await {
        Ok(player) => super::describe(player.skip().await, "Skipped"),
        Err(problem) => problem.to_string(),
    };
    ctx.say(reply).await?;
    Ok(())
}
