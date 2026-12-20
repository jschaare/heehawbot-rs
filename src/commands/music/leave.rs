use crate::{
    CommandResult, Context,
    components::player::{Player, leave_orphaned_call},
};

const LEFT: &str = "Left voice channel";
const FAILED: &str = "Could not leave the voice channel, try again in a moment";

#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn leave(ctx: Context<'_>) -> CommandResult {
    ctx.defer_ephemeral().await?;

    let reply = if Player::get(ctx).is_some() {
        match Player::controlled_by(ctx).await {
            Ok(player) => match player.leave().await {
                Ok(()) => LEFT,
                Err(_) => FAILED,
            },
            Err(problem) => problem,
        }
    } else {
        match leave_orphaned_call(ctx).await {
            Ok(true) => LEFT,
            Ok(false) => "Not in a voice channel",
            Err(_) => FAILED,
        }
    };
    ctx.say(reply).await?;
    Ok(())
}
