//! `/add` (track, funny_image) and `/funny_image`.
//!
//! Port of `src/commands/add_track.ts` and `src/commands/funny.ts`. Image uploads keep the
//! filename reservation logic so concurrent uploads cannot pick the same pool name, and the
//! random picker keeps a per-pool bag so consecutive picks are not the same image group.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use indexmap::IndexMap;
use serenity::all::{
    Attachment, CommandInteraction, CommandOptionType, CreateAttachment, CreateCommandOption,
    CreateInteractionResponseFollowup, EditInteractionResponse, GuildId, UserId,
};
use serenity::client::Context;
use unicode_normalization::UnicodeNormalization;

use super::{Command, option_attachment, option_string};
use crate::app::App;
use crate::logger::root;
use crate::modules::google::{FOLDER_ID, Google, PublicationError};
use crate::modules::track_upload::{Outcome, TrackUploads};
use crate::storage::{self, Key, Value};

const IMAGE_LIMIT: u64 = 25 * 1024 * 1024;
const MEDIA_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ACTIVE_MEDIA: usize = 2;

static ACTIVE_MEDIA: AtomicUsize = AtomicUsize::new(0);

type FolderReservations = IndexMap<String, Option<String>>;

/// Per-folder filename reservations: name -> uploaded file id (once known).
static RESERVATIONS: LazyLock<Mutex<IndexMap<String, FolderReservations>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static ALLOCATION: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

struct Selection {
    pool: Vec<Vec<String>>,
    remaining: Vec<Vec<String>>,
    last: Option<Vec<String>>,
}

static SELECTION: LazyLock<Mutex<Selection>> = LazyLock::new(|| {
    Mutex::new(Selection {
        pool: Vec::new(),
        remaining: Vec::new(),
        last: None,
    })
});

pub fn command() -> Command {
    Command::new("add", "Add media to the pool")
        .dm_permission(false)
        .subcommands(vec![track(), funny_upload()])
}

pub fn funny_image() -> Command {
    Command::new("funny_image", "see what happens")
        .run(|ctx, app, interaction| Box::pin(funny_send(ctx, app, interaction)))
}

fn track() -> Command {
    Command::new("track", "add a YouTube audio track to the music pool")
        .dm_permission(false)
        .options(vec![
            CreateCommandOption::new(CommandOptionType::String, "url", "YouTube video URL")
                .required(true),
        ])
        .run(|ctx, app, interaction| Box::pin(track_upload(ctx, app, interaction)))
}

fn funny_upload() -> Command {
    Command::new("funny_image", "add an image to the funny image pool")
        .options(vec![
            CreateCommandOption::new(CommandOptionType::Attachment, "image", "the image to add")
                .required(true),
        ])
        .run(|ctx, app, interaction| Box::pin(funny_upload_execute(ctx, app, interaction)))
}

async fn map_dataset(key: Key) -> Result<IndexMap<String, String>> {
    match storage::get(key).await? {
        Some(Value::Map(map)) => Ok(map),
        _ => Ok(IndexMap::new()),
    }
}

async fn member_roles(ctx: &Context, guild_id: GuildId, user_id: UserId) -> Option<Vec<String>> {
    if let Some(member) = ctx
        .cache
        .guild(guild_id)
        .and_then(|guild| guild.members.get(&user_id).cloned())
    {
        return Some(member.roles.iter().map(ToString::to_string).collect());
    }
    guild_id
        .member(&ctx.http, user_id)
        .await
        .ok()
        .map(|member| member.roles.iter().map(ToString::to_string).collect())
}

async fn owner_id(ctx: &Context, guild_id: GuildId) -> Option<UserId> {
    ctx.cache.guild(guild_id).map(|guild| guild.owner_id)
}

async fn has_upload_role(
    ctx: &Context,
    guild_id: GuildId,
    user_id: UserId,
    role: Option<&String>,
) -> bool {
    if Some(user_id) == owner_id(ctx, guild_id).await {
        return true;
    }
    let Some(role) = role.filter(|role| !role.is_empty()) else {
        return false;
    };
    member_roles(ctx, guild_id, user_id)
        .await
        .is_some_and(|roles| roles.iter().any(|owned| owned == role))
}

async fn defer(ctx: &Context, interaction: &CommandInteraction) {
    let _ = interaction.defer_ephemeral(&ctx.http).await;
}

async fn edit(ctx: &Context, interaction: &CommandInteraction, content: impl Into<String>) {
    let _ = interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(content)
                .allowed_mentions(serenity::all::CreateAllowedMentions::new()),
        )
        .await;
}

async fn track_upload(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    defer(&ctx, &interaction).await;
    let Some(guild_id) = interaction.guild_id else {
        edit(&ctx, &interaction, "use this command in the server").await;
        return Ok(());
    };
    let roles = map_dataset(Key::Roles).await?;
    let role = roles.get("add_track_command");
    if role.is_none_or(|role| role.is_empty() || !role.bytes().all(|byte| byte.is_ascii_digit())) {
        edit(&ctx, &interaction, "track upload role is not configured").await;
        return Ok(());
    }
    if !has_upload_role(&ctx, guild_id, interaction.user.id, role).await {
        edit(&ctx, &interaction, "nie masz permisji elo").await;
        return Ok(());
    }
    let google_settings = map_dataset(Key::Google).await?;
    let folder = google_settings.get("audio").cloned().unwrap_or_default();
    if folder.trim().is_empty() || folder == FOLDER_ID {
        edit(&ctx, &interaction, "audio subfolder is not configured").await;
        return Ok(());
    }
    let Some(url) = option_string(&interaction, "url") else {
        edit(&ctx, &interaction, "provide an HTTPS YouTube video URL").await;
        return Ok(());
    };

    let (Some(uploads), Some(google)) = (
        app.service::<TrackUploads>().await,
        app.service::<Google>().await,
    ) else {
        edit(&ctx, &interaction, "couldn't start track upload; try later").await;
        return Ok(());
    };

    match uploads.upload(&google, url, &folder).await {
        Ok((id, name)) => {
            edit(
                &ctx,
                &interaction,
                format!("saved {name} to the pool (file ID: {id})."),
            )
            .await;
        }
        Err(error) => {
            root().scope("add track").error(format!(
                "Track upload failed ({:?}): {}",
                error.outcome, error.cause
            ));
            let content = match error.outcome {
                Outcome::Ambiguous => {
                    "track saved; upload could not be confirmed. check the pool before uploading again"
                        .to_string()
                }
                Outcome::NotUploaded => error.to_string(),
            };
            edit(&ctx, &interaction, content).await;
        }
    }
    Ok(())
}

fn is_image(name: &str) -> bool {
    let Some(dot) = name.rfind('.') else {
        return false;
    };
    matches!(
        name[dot + 1..].to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp"
    )
}

fn extname(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot..].to_string(),
        _ => String::new(),
    }
}

fn normalize_filename(original: &str, existing: &HashSet<String>) -> String {
    let ext = extname(original).to_lowercase();
    let stem = &original[..original.len() - extname(original).len()];
    let mut base: String = stem
        .nfkd()
        .filter(|character| !(0x0300..=0x036f).contains(&(*character as u32)))
        .collect::<String>()
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect();
    base = base.trim_matches('_').to_string();
    if base.is_empty() {
        base = "image".to_string();
    }
    let mut filename = format!("{base}{ext}");
    let mut counter = 1;
    while existing.contains(&filename) {
        filename = format!("{base}_{counter}{ext}");
        counter += 1;
    }
    filename
}

/// Allocates a pool filename under a global lock; the reservation is dropped by the caller on
/// a proven failed upload.
async fn reserve_filename(google: &Google, folder: &str, original: &str) -> Result<String> {
    let _guard = ALLOCATION.lock().await;
    let files = google.list_files(Some(folder)).await?;
    let mut reservations = RESERVATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let folder_reservations = reservations.entry(folder.to_string()).or_default();
    let names: Vec<String> = folder_reservations.keys().cloned().collect();
    for name in names {
        let known = folder_reservations
            .get(&name)
            .and_then(|id| id.clone())
            .is_some_and(|id| files.iter().any(|file| file.id == id && file.name == name));
        if known {
            folder_reservations.shift_remove(&name);
        }
    }
    let mut existing: HashSet<String> = files.iter().map(|file| file.name.clone()).collect();
    existing.extend(folder_reservations.keys().cloned());
    let filename = normalize_filename(original, &existing);
    folder_reservations.insert(filename.clone(), None);
    Ok(filename)
}

fn release_reservation(folder: &str, filename: &str) {
    if let Ok(mut reservations) = RESERVATIONS.lock()
        && let Some(folder_reservations) = reservations.get_mut(folder)
    {
        folder_reservations.shift_remove(filename);
    }
}

fn confirm_reservation(folder: &str, filename: &str, file_id: &str) {
    if let Ok(mut reservations) = RESERVATIONS.lock()
        && let Some(folder_reservations) = reservations.get_mut(folder)
        && let Some(entry) = folder_reservations.get_mut(filename)
    {
        *entry = Some(file_id.to_string());
    }
}

/// Two sequential refreshes: join the in-flight scan, then scan again so the new file is found.
fn refresh_after(google: Arc<Google>) {
    tokio::spawn(async move {
        let _ = google.refresh_files().await;
        let _ = google.refresh_files().await;
    });
}

async fn read_google_image(google: &Google, file_id: &str, limit: u64) -> Result<Vec<u8>> {
    let mut download = google.stream_file(file_id).await?;
    let read = async {
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = download.next_chunk().await? {
            if bytes.len() as u64 + chunk.len() as u64 > limit {
                bail!("Image exceeds {limit} byte limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    };
    tokio::time::timeout(MEDIA_TIMEOUT, read)
        .await
        .map_err(|_| anyhow!("Image transfer timed out"))?
}

async fn read_attachment(attachment: &Attachment, limit: u64) -> Result<Vec<u8>> {
    if u64::from(attachment.size) > limit {
        bail!("Image exceeds {limit} byte limit");
    }
    let read = async {
        let response = reqwest::Client::new()
            .get(&attachment.url)
            .send()
            .await
            .map_err(|error| anyhow!("Failed to download attachment: {error}"))?;
        if !response.status().is_success() {
            bail!("Failed to download attachment: HTTP {}", response.status());
        }
        let mut response = response;
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| anyhow!("Failed to download attachment: {error}"))?
        {
            if bytes.len() as u64 + chunk.len() as u64 > limit {
                bail!("Image exceeds {limit} byte limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    };
    tokio::time::timeout(MEDIA_TIMEOUT, read)
        .await
        .map_err(|_| anyhow!("Image transfer timed out"))?
}

async fn funny_upload_execute(
    ctx: Context,
    app: Arc<App>,
    interaction: CommandInteraction,
) -> Result<()> {
    let Some(guild_id) = interaction.guild_id else {
        return Ok(());
    };
    defer(&ctx, &interaction).await;
    if ACTIVE_MEDIA.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE_MEDIA {
        ACTIVE_MEDIA.fetch_sub(1, Ordering::SeqCst);
        edit(&ctx, &interaction, "image transfers busy; try later").await;
        return Ok(());
    }

    let result = upload_funny_image(&ctx, &app, &interaction, guild_id).await;
    ACTIVE_MEDIA.fetch_sub(1, Ordering::SeqCst);
    if let Err(error) = result {
        root()
            .scope("add funny_image")
            .error(format!("Failed to upload funny image: {error:#}"));
        edit(
            &ctx,
            &interaction,
            "couldn't confirm upload (transfer failed or image too large). check the pool before uploading again.",
        )
        .await;
    }
    Ok(())
}

async fn upload_funny_image(
    ctx: &Context,
    app: &Arc<App>,
    interaction: &CommandInteraction,
    guild_id: GuildId,
) -> Result<()> {
    let roles = map_dataset(Key::Roles).await?;
    if roles.is_empty() {
        edit(ctx, interaction, "upload role is not configured").await;
        return Ok(());
    }
    if !has_upload_role(
        ctx,
        guild_id,
        interaction.user.id,
        roles.get("add_funny_image"),
    )
    .await
    {
        edit(ctx, interaction, "nie masz permisji elo").await;
        return Ok(());
    }
    let Some(attachment) = option_attachment(interaction, "image") else {
        edit(ctx, interaction, "no attachment found").await;
        return Ok(());
    };
    if !is_image(&attachment.filename) {
        edit(
            ctx,
            interaction,
            "supported images: JPG, JPEG, PNG, GIF, WebP",
        )
        .await;
        return Ok(());
    }
    let original_name = attachment.filename.clone();
    let buffer = match read_attachment(attachment, IMAGE_LIMIT).await {
        Ok(buffer) => buffer,
        Err(error) => {
            edit(ctx, interaction, format!("couldn't read image: {error}")).await;
            return Ok(());
        }
    };

    let (Some(google), folder_id) = (
        app.service::<Google>().await,
        map_dataset(Key::Google)
            .await?
            .get("funny")
            .cloned()
            .unwrap_or_else(|| FOLDER_ID.to_string()),
    ) else {
        edit(ctx, interaction, "couldn't start upload; try later").await;
        return Ok(());
    };
    let folder = if folder_id.trim().is_empty() {
        FOLDER_ID.to_string()
    } else {
        folder_id
    };
    let filename = reserve_filename(&google, &folder, &original_name).await?;
    let extension = extname(&filename).trim_start_matches('.').to_lowercase();
    let mime = format!(
        "image/{}",
        if extension == "jpg" {
            "jpeg"
        } else {
            &extension
        }
    );

    match google
        .upload_and_publish(buffer, &filename, &mime, Some(&folder))
        .await
    {
        Ok(link) => {
            if let Some(id) = link.split("id=").nth(1) {
                confirm_reservation(&folder, &filename, id);
            }
            refresh_after(google);
            edit(ctx, interaction, format!("saved `{filename}` to the pool.")).await;
        }
        Err(error) => {
            if let Some(publication) = error.downcast_ref::<PublicationError>() {
                confirm_reservation(&folder, &filename, &publication.file_id);
                refresh_after(google);
                edit(
                    ctx,
                    interaction,
                    format!(
                        "uploaded `{filename}` (file ID: {}), but public sharing failed. the file is saved; do not upload it again.",
                        publication.file_id
                    ),
                )
                .await;
            } else {
                // nothing was created: the reserved name is safe to reuse
                release_reservation(&folder, &filename);
                edit(
                    ctx,
                    interaction,
                    format!("couldn't upload `{filename}` (transfer failed or image too large)."),
                )
                .await;
            }
        }
    }
    Ok(())
}

fn image_group(name: &str) -> Option<(String, u64)> {
    if !is_image(name) {
        return None;
    }
    let dot = name.rfind('.')?;
    let (stem, ext) = (&name[..dot], &name[dot..]);
    let digits: String = stem
        .chars()
        .rev()
        .take_while(|character| character.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let base = &stem[..stem.len() - digits.len()];
    let index = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    Some((format!("{base}{ext}"), index))
}

async fn image_groups(google: &Google) -> Result<(String, Vec<Vec<(String, String)>>)> {
    let folder = map_dataset(Key::Google)
        .await?
        .get("funny")
        .cloned()
        .filter(|folder| !folder.trim().is_empty())
        .unwrap_or_else(|| FOLDER_ID.to_string());
    let files = google.list_files(Some(&folder)).await?;
    type ImageGroup = Vec<(u64, (String, String))>;
    let mut groups: IndexMap<String, ImageGroup> = IndexMap::new();
    for file in files {
        if let Some((key, index)) = image_group(&file.name) {
            groups
                .entry(key)
                .or_default()
                .push((index, (file.id, file.name)));
        }
    }
    let groups = groups
        .into_values()
        .map(|mut group| {
            group.sort_by_key(|(index, _)| *index);
            group.into_iter().map(|(_, file)| file).collect()
        })
        .collect();
    Ok((folder, groups))
}

async fn funny_send(ctx: Context, app: Arc<App>, interaction: CommandInteraction) -> Result<()> {
    if interaction.guild_id.is_none() {
        return Ok(());
    }
    if let Err(error) = interaction.defer(&ctx.http).await {
        return Err(error.into());
    }
    if ACTIVE_MEDIA.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE_MEDIA {
        ACTIVE_MEDIA.fetch_sub(1, Ordering::SeqCst);
        edit(&ctx, &interaction, "image transfers busy; try later").await;
        return Ok(());
    }
    let result = send_funny_image(&ctx, &app, &interaction).await;
    ACTIVE_MEDIA.fetch_sub(1, Ordering::SeqCst);
    if let Err(error) = result {
        root()
            .scope("funny_image")
            .error(format!("Failed to send funny image: {error:#}"));
        edit(
            &ctx,
            &interaction,
            "couldn't send image (transfer failed or image too large)",
        )
        .await;
    }
    Ok(())
}

async fn send_funny_image(
    ctx: &Context,
    app: &Arc<App>,
    interaction: &CommandInteraction,
) -> Result<()> {
    let Some(google) = app.service::<Google>().await else {
        bail!("google is unavailable");
    };
    let (_, groups) = image_groups(&google).await?;
    if groups.is_empty() {
        edit(ctx, interaction, "no images in the pool").await;
        return Ok(());
    }
    let ids: Vec<Vec<String>> = groups
        .iter()
        .map(|group| {
            let mut ids: Vec<String> = group.iter().map(|(id, _)| id.clone()).collect();
            ids.sort();
            ids
        })
        .collect();
    let mut pool = ids.clone();
    pool.sort();

    let selected_index = {
        let mut selection = SELECTION
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if selection.pool != pool || selection.remaining.is_empty() {
            selection.pool = pool.clone();
            selection.remaining = ids.clone();
        }
        let candidates: Vec<Vec<String>> = if selection.remaining.len() > 1 {
            selection
                .remaining
                .iter()
                .filter(|group| selection.last.as_ref() != Some(*group))
                .cloned()
                .collect()
        } else {
            selection.remaining.clone()
        };
        let mut rng = crate::commands::nicknames::Rng::new();
        let pick = candidates[rng.below(candidates.len())].clone();
        if let Some(position) = selection.remaining.iter().position(|group| *group == pick) {
            selection.remaining.remove(position);
        }
        selection.last = Some(pick.clone());
        ids.iter().position(|group| *group == pick).unwrap_or(0)
    };

    let group = &groups[selected_index];
    let (first, rest) = group.split_first().expect("groups are nonempty");
    let bytes = read_google_image(&google, &first.0, IMAGE_LIMIT).await?;
    interaction
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .new_attachment(CreateAttachment::bytes(bytes, first.1.clone())),
        )
        .await?;
    for (id, name) in rest {
        let bytes = read_google_image(&google, id, IMAGE_LIMIT).await?;
        interaction
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .add_file(CreateAttachment::bytes(bytes, name.clone())),
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_filenames_like_the_typescript_version() {
        let mut existing = HashSet::new();
        assert_eq!(
            normalize_filename("Śmieć Foto.PNG", &existing),
            "smiec_foto.png"
        );
        assert_eq!(normalize_filename("!!!.jpg", &existing), "image.jpg");
        existing.insert("smiec_foto.png".to_string());
        assert_eq!(
            normalize_filename("Śmieć Foto.PNG", &existing),
            "smiec_foto_1.png"
        );
    }

    #[test]
    fn groups_numbered_images_by_base_name() {
        assert_eq!(image_group("cat.jpg"), Some(("cat.jpg".into(), 0)));
        assert_eq!(image_group("cat2.jpg"), Some(("cat.jpg".into(), 2)));
        assert_eq!(image_group("cat2x.jpg"), Some(("cat2x.jpg".into(), 0)));
        assert_eq!(image_group("cat.tar.gz"), None);
        assert_eq!(image_group("notes.txt"), None);
    }

    #[test]
    fn extension_handling_is_case_insensitive() {
        assert!(is_image("CAT.JPG"));
        assert!(is_image("cat.webp"));
        assert!(!is_image("cat.svg"));
        assert_eq!(extname("a.TAR.GZ"), ".GZ");
        assert_eq!(extname("noext"), "");
    }
}
