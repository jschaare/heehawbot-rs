use crate::{CommandResult, Context, components::player::Player};

#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn resume(ctx: Context<'_>) -> CommandResult {
    let reply = match Player::controlled_by(ctx).await {
        Ok(player) => super::describe(player.resume().await, "Resumed"),
        Err(problem) => problem.to_string(),
    };
    ctx.say(reply).await?;
    Ok(())
}
