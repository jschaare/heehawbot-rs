use crate::{CommandResult, Context, components::player::Player};

#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn pause(ctx: Context<'_>) -> CommandResult {
    let reply = match Player::controlled_by(ctx).await {
        Ok(player) => super::describe(player.pause().await, "Paused"),
        Err(problem) => problem.to_string(),
    };
    ctx.say(reply).await?;
    Ok(())
}
