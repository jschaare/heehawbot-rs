use crate::{
    CommandResult, Context,
    components::player::{Player, check_join},
    http_client,
};

#[poise::command(slash_command, prefix_command, guild_only, ephemeral)]
pub async fn join(ctx: Context<'_>) -> CommandResult {
    if let Err(err) = check_join(ctx).await {
        ctx.say(err.to_string()).await?;
        return Ok(());
    }
    ctx.defer_ephemeral().await?;

    let reply = match Player::join(ctx, http_client(ctx).await).await {
        Ok(_) => "Joined voice channel!".to_string(),
        Err(err) => err.to_string(),
    };
    ctx.say(reply).await?;
    Ok(())
}
