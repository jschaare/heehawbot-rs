use crate::{CommandResult, Context, components::player::Player};

#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn clear(ctx: Context<'_>) -> CommandResult {
    let reply = match Player::controlled_by(ctx).await {
        Ok(player) => match player.clear().await {
            0 => "Nothing is queued",
            _ => "Cleared the queue",
        },
        Err(problem) => problem,
    };
    ctx.say(reply).await?;
    Ok(())
}
