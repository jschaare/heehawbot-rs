use crate::{CommandResult, Context, components::player::Player};

/// Reposts the player embed at the bottom of this channel.
#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn queue(ctx: Context<'_>) -> CommandResult {
    let reply = match Player::get(ctx) {
        Some(player) => {
            player.post_to(ctx.channel_id());
            "Here you go"
        }
        None => "Nothing is queued",
    };
    ctx.say(reply).await?;
    Ok(())
}
