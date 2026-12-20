use crate::components::{
    embed::{queued_embed, searching_embed},
    player::{Player, check_join},
};
use crate::{CommandResult, Context, http_client};

use poise::{CreateReply, ReplyHandle};
use serenity::all::CreateEmbed;
use tracing::warn;

#[poise::command(slash_command, prefix_command, guild_only)]
pub async fn play(
    ctx: Context<'_>,
    #[description = "url or search query"]
    #[rest]
    query: String,
) -> CommandResult {
    if let Err(err) = check_join(ctx).await {
        ctx.send(
            CreateReply::default()
                .content(err.to_string())
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    // Joining can take longer than Discord's response deadline
    let response = ctx
        .send(CreateReply::default().embed(searching_embed(&query)))
        .await?;

    let player = match Player::join(ctx, http_client(ctx).await).await {
        Ok(player) => player,
        Err(err) => {
            show(ctx, &response, failure_embed(&err.to_string())).await;
            return Ok(());
        }
    };

    match player.enqueue(&query, ctx.author()).await {
        Ok(track) => {
            show(ctx, &response, queued_embed(&track)).await;
            player.post_to(ctx.channel_id());
        }
        Err(err) => show(ctx, &response, failure_embed(err.user_message())).await,
    }
    Ok(())
}

fn failure_embed(reason: &str) -> CreateEmbed {
    CreateEmbed::default()
        .title("Unable to play your song, oops...")
        .description(reason)
}

/// Only logs failures, so the song still plays
async fn show(ctx: Context<'_>, response: &ReplyHandle<'_>, embed: CreateEmbed) {
    if let Err(err) = response
        .edit(ctx, CreateReply::default().embed(embed))
        .await
    {
        warn!("failed to update reply to /play: {err}");
    }
}
