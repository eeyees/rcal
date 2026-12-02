use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Local};
use std::collections::HashMap;

use crate::model::{AuthType, CalDavAccount, Calendar, Event, ProviderType, SyncStatus};
use crate::storage::Database;
use crate::sync::caldav::CalDavClient;
use crate::sync::google::GoogleCalendarClient;
use crate::sync::ical;
use crate::sync::microsoft::MicrosoftCalendarClient;
use crate::sync::oauth::OAuth2Config;

#[derive(Debug, Default, Clone)]
pub struct SyncResult {
    pub accounts_synced: usize,
    pub events_pushed: usize,
    pub events_pulled: usize,
    pub errors: Vec<String>,
}

pub struct SyncEngine;

impl SyncEngine {
    /// Synchronize all registered accounts with local database
    pub async fn sync_all(db: &Database) -> SyncResult {
        let mut result = SyncResult::default();

        let accounts = match db.get_accounts() {
            Ok(accs) => accs,
            Err(e) => {
                result
                    .errors
                    .push(format!("Failed to read accounts: {}", e));
                return result;
            }
        };

        if accounts.is_empty() {
            return result;
        }

        for acc in &accounts {
            match Self::sync_account(db, acc).await {
                Ok((pushed, pulled)) => {
                    result.accounts_synced += 1;
                    result.events_pushed += pushed;
                    result.events_pulled += pulled;

                    let _ = db.update_account_last_synced(&acc.id, Local::now());
                }
                Err(err) => {
                    result.errors.push(format!("{}: {}", acc.name, err));
                }
            }
        }

        result
    }

    pub async fn sync_account(db: &Database, account: &CalDavAccount) -> Result<(usize, usize)> {
        match account.provider {
            ProviderType::Google => Self::sync_google(db, account).await,
            ProviderType::Microsoft => Self::sync_microsoft(db, account).await,
            ProviderType::Samsung => {
                if account.auth_type == AuthType::OAuth2 {
                    Self::sync_microsoft(db, account).await
                } else {
                    Self::sync_caldav(db, account).await
                }
            }
            ProviderType::Apple | ProviderType::Naver | ProviderType::Local => {
                Self::sync_caldav(db, account).await
            }
        }
    }

    /// Returns true if an OAuth2 account's access token is missing or within 60s of expiring
    /// and a refresh token is available.
    pub fn needs_token_refresh(account: &CalDavAccount, now: DateTime<Local>) -> bool {
        if account.auth_type != AuthType::OAuth2 {
            return false;
        }
        let has_refresh = account
            .refresh_token
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_refresh {
            return false;
        }
        let missing_access = account
            .access_token
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        if missing_access {
            return true;
        }
        account
            .token_expires_at
            .map(|exp| exp <= now + chrono::Duration::seconds(60))
            .unwrap_or(false)
    }

    /// Builds the OAuth2Config corresponding to an account's provider and stored client credentials.
    pub fn oauth_config_for_account(account: &CalDavAccount) -> Option<OAuth2Config> {
        let potential_secret = (!account.password.trim().is_empty()
            && account.access_token.as_deref() != Some(account.password.as_str()))
        .then_some(account.password.as_str());

        match account.provider {
            ProviderType::Google => {
                let (cid, csec) = OAuth2Config::resolve_google_credentials(
                    account.client_id.as_deref(),
                    potential_secret,
                );
                Some(OAuth2Config::for_google(&cid, &csec))
            }
            ProviderType::Microsoft | ProviderType::Samsung => {
                let (cid, csec) = OAuth2Config::resolve_microsoft_credentials(
                    account.client_id.as_deref(),
                    potential_secret,
                );
                Some(OAuth2Config::for_microsoft(&cid, &csec))
            }
            _ => None,
        }
    }

    /// Returns true if an error appears to be an HTTP 401 / expired-token authentication failure.
    pub fn is_unauthorized_error(err: &anyhow::Error) -> bool {
        let lower = format!("{:#}", err).to_ascii_lowercase();
        lower.contains("401")
            || lower.contains("unauthorized")
            || lower.contains("invalidauthenticationtoken")
            || lower.contains("invalid_token")
            || lower.contains("token is expired")
            || lower.contains("unauthenticated")
    }

    /// Refreshes an OAuth2 account's access token using its refresh_token and persists it to DB.
    pub async fn refresh_oauth_account(
        db: &Database,
        account: &CalDavAccount,
    ) -> Result<CalDavAccount> {
        let refresh_token = account
            .refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("No refresh token available for {}", account.name))?;

        let cfg = Self::oauth_config_for_account(account)
            .ok_or_else(|| anyhow!("OAuth2 not supported for provider {:?}", account.provider))?;

        let token_resp = cfg.refresh_access_token(refresh_token).await?;

        let mut updated = account.clone();
        let password_held_access_token =
            account.access_token.as_deref() == Some(account.password.as_str());
        if password_held_access_token || updated.password.trim().is_empty() {
            updated.password = token_resp.access_token.clone();
        }
        updated.access_token = Some(token_resp.access_token);
        if let Some(new_rt) = token_resp.refresh_token.filter(|s| !s.trim().is_empty()) {
            updated.refresh_token = Some(new_rt);
        }
        if let Some(secs) = token_resp.expires_in {
            updated.token_expires_at = Some(Local::now() + chrono::Duration::seconds(secs));
        }

        db.save_account(&updated)?;
        Ok(updated)
    }

    async fn ensure_valid_oauth_account(db: &Database, account: &CalDavAccount) -> CalDavAccount {
        if Self::needs_token_refresh(account, Local::now()) {
            if let Ok(refreshed) = Self::refresh_oauth_account(db, account).await {
                return refreshed;
            }
        }
        account.clone()
    }

    fn upsert_pulled_events(
        db: &Database,
        local_cal_id: &str,
        pulled_events: Vec<Event>,
    ) -> Result<usize> {
        let existing_events = db.get_events_by_calendar(local_cal_id)?;
        let mut by_remote_id: HashMap<String, Event> = HashMap::new();
        for ev in existing_events {
            if let Some(ref r_id) = ev.remote_id {
                by_remote_id.insert(r_id.clone(), ev);
            }
        }

        let mut pulled_count = 0;
        for ev in pulled_events {
            if let Some(ref r_id) = ev.remote_id {
                if let Some(existing_ev) = by_remote_id.get(r_id) {
                    // Never clobber pending local edits or pending deletions
                    if existing_ev.sync_status == SyncStatus::Synced && existing_ev.etag != ev.etag
                    {
                        let mut updated = ev;
                        updated.id = existing_ev.id.clone();
                        db.save_event(&updated)?;
                        pulled_count += 1;
                    }
                    continue;
                }
            }
            db.save_event(&ev)?;
            pulled_count += 1;
        }
        Ok(pulled_count)
    }

    // Google Calendar Sync
    async fn sync_google(db: &Database, account: &CalDavAccount) -> Result<(usize, usize)> {
        let mut active_account = Self::ensure_valid_oauth_account(db, account).await;
        let token = active_account
            .access_token
            .as_deref()
            .unwrap_or(&active_account.password);
        let mut client = GoogleCalendarClient::new(token.to_string());

        let remote_cals = match client.list_calendars().await {
            Ok(cals) => cals,
            Err(err)
                if Self::is_unauthorized_error(&err) && active_account.refresh_token.is_some() =>
            {
                active_account = Self::refresh_oauth_account(db, &active_account).await?;
                let new_token = active_account
                    .access_token
                    .as_deref()
                    .unwrap_or(&active_account.password);
                client = GoogleCalendarClient::new(new_token.to_string());
                client
                    .list_calendars()
                    .await
                    .with_context(|| "Google calendar list failed after token refresh")?
            }
            Err(err) => return Err(err).with_context(|| "Google calendar list failed"),
        };

        let local_cals = db.get_calendars()?;
        let mut active_calendar_mappings = Vec::new();

        for r_cal in remote_cals {
            let existing = local_cals.iter().find(|c| {
                c.account_id.as_deref() == Some(&active_account.id)
                    && c.remote_url.as_deref() == Some(&r_cal.href)
            });

            let local_cal_id = if let Some(found) = existing {
                found.id.clone()
            } else {
                let new_cal = Calendar {
                    id: format!("cal_google_{}", uuid::Uuid::new_v4()),
                    account_id: Some(active_account.id.clone()),
                    name: format!("{} (Google)", r_cal.name),
                    color_code: r_cal.color_code.unwrap_or_else(|| "#4285F4".to_string()),
                    provider: ProviderType::Google,
                    enabled: true,
                    is_default: false,
                    remote_url: Some(r_cal.href.clone()),
                    ctag: None,
                };
                db.save_calendar(&new_cal)?;
                new_cal.id
            };

            active_calendar_mappings.push((local_cal_id, r_cal.href));
        }

        let mut total_pushed = 0;
        let mut total_pulled = 0;

        for (local_cal_id, google_cal_id) in active_calendar_mappings {
            // Push pending local events
            let pending_events = db.get_pending_sync_events(&local_cal_id)?;
            for mut ev in pending_events {
                match ev.sync_status {
                    SyncStatus::CreatedLocally => {
                        if let Ok((remote_id, etag)) =
                            client.insert_event(&google_cal_id, &ev).await
                        {
                            ev.remote_id = Some(remote_id);
                            ev.etag = etag;
                            ev.sync_status = SyncStatus::Synced;
                            db.save_event(&ev)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::UpdatedLocally => {
                        if let Some(ref r_id) = ev.remote_id {
                            if let Ok(etag) = client.update_event(&google_cal_id, r_id, &ev).await {
                                ev.etag = etag;
                                ev.sync_status = SyncStatus::Synced;
                                db.save_event(&ev)?;
                                total_pushed += 1;
                            }
                        }
                    }
                    SyncStatus::DeletedLocally => {
                        let remote_ok = match ev.remote_id {
                            Some(ref r_id) => {
                                client.delete_event(&google_cal_id, r_id).await.is_ok()
                            }
                            None => true,
                        };
                        if remote_ok {
                            db.purge_event(&ev.id)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::Synced => {}
                }
            }

            // Pull events from Google
            let events = client
                .list_events(&google_cal_id, &local_cal_id)
                .await
                .with_context(|| {
                    format!(
                        "Failed to list events for Google calendar {}",
                        google_cal_id
                    )
                })?;
            total_pulled += Self::upsert_pulled_events(db, &local_cal_id, events)?;
        }

        Ok((total_pushed, total_pulled))
    }

    // Microsoft 365 Sync
    async fn sync_microsoft(db: &Database, account: &CalDavAccount) -> Result<(usize, usize)> {
        let mut active_account = Self::ensure_valid_oauth_account(db, account).await;
        let token = active_account
            .access_token
            .as_deref()
            .unwrap_or(&active_account.password);
        let mut client = MicrosoftCalendarClient::new(token.to_string());

        let remote_cals = match client.list_calendars().await {
            Ok(cals) => cals,
            Err(err)
                if Self::is_unauthorized_error(&err) && active_account.refresh_token.is_some() =>
            {
                active_account = Self::refresh_oauth_account(db, &active_account).await?;
                let new_token = active_account
                    .access_token
                    .as_deref()
                    .unwrap_or(&active_account.password);
                client = MicrosoftCalendarClient::new(new_token.to_string());
                client
                    .list_calendars()
                    .await
                    .with_context(|| "Microsoft calendar list failed after token refresh")?
            }
            Err(err) => return Err(err).with_context(|| "Microsoft calendar list failed"),
        };

        let local_cals = db.get_calendars()?;
        let mut active_calendar_mappings = Vec::new();

        for r_cal in remote_cals {
            let existing = local_cals.iter().find(|c| {
                c.account_id.as_deref() == Some(&active_account.id)
                    && c.remote_url.as_deref() == Some(&r_cal.href)
            });

            let local_cal_id = if let Some(found) = existing {
                found.id.clone()
            } else {
                let default_color = if active_account.provider == ProviderType::Samsung {
                    "#034EA2"
                } else {
                    "#0078D4"
                };
                let suffix = if active_account.provider == ProviderType::Samsung {
                    "Samsung"
                } else {
                    "MS 365"
                };
                let new_cal = Calendar {
                    id: format!("cal_ms_{}", uuid::Uuid::new_v4()),
                    account_id: Some(active_account.id.clone()),
                    name: format!("{} ({})", r_cal.name, suffix),
                    color_code: r_cal
                        .color_code
                        .unwrap_or_else(|| default_color.to_string()),
                    provider: active_account.provider,
                    enabled: true,
                    is_default: false,
                    remote_url: Some(r_cal.href.clone()),
                    ctag: None,
                };
                db.save_calendar(&new_cal)?;
                new_cal.id
            };

            active_calendar_mappings.push((local_cal_id, r_cal.href));
        }

        let mut total_pushed = 0;
        let mut total_pulled = 0;

        for (local_cal_id, ms_cal_id) in active_calendar_mappings {
            // Push pending local events
            let pending_events = db.get_pending_sync_events(&local_cal_id)?;
            for mut ev in pending_events {
                match ev.sync_status {
                    SyncStatus::CreatedLocally => {
                        if let Ok((remote_id, change_key)) =
                            client.insert_event(&ms_cal_id, &ev).await
                        {
                            ev.remote_id = Some(remote_id);
                            ev.etag = change_key;
                            ev.sync_status = SyncStatus::Synced;
                            db.save_event(&ev)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::UpdatedLocally => {
                        if let Some(ref r_id) = ev.remote_id {
                            if let Ok(change_key) = client.update_event(&ms_cal_id, r_id, &ev).await
                            {
                                ev.etag = change_key;
                                ev.sync_status = SyncStatus::Synced;
                                db.save_event(&ev)?;
                                total_pushed += 1;
                            }
                        }
                    }
                    SyncStatus::DeletedLocally => {
                        let remote_ok = match ev.remote_id {
                            Some(ref r_id) => client.delete_event(&ms_cal_id, r_id).await.is_ok(),
                            None => true,
                        };
                        if remote_ok {
                            db.purge_event(&ev.id)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::Synced => {}
                }
            }

            // Pull events from Microsoft
            let events = client
                .list_events(&ms_cal_id, &local_cal_id)
                .await
                .with_context(|| {
                    format!("Failed to list events for Microsoft calendar {}", ms_cal_id)
                })?;
            total_pulled += Self::upsert_pulled_events(db, &local_cal_id, events)?;
        }

        Ok((total_pushed, total_pulled))
    }

    // CalDAV Sync (Apple iCloud, Naver, Samsung CalDAV, Generic)
    async fn sync_caldav(db: &Database, account: &CalDavAccount) -> Result<(usize, usize)> {
        let client = CalDavClient::new(
            &account.url,
            account.username.clone(),
            account.password.clone(),
        )
        .with_context(|| format!("Failed to create client for {}", account.name))?;

        let remote_cals = client
            .discover_calendars()
            .await
            .with_context(|| "Calendar discovery failed")?;

        let local_cals = db.get_calendars()?;
        let mut active_calendar_mappings = Vec::new();

        for r_cal in remote_cals {
            let existing = local_cals.iter().find(|c| {
                c.account_id.as_deref() == Some(&account.id)
                    && c.remote_url.as_deref() == Some(&r_cal.href)
            });

            let local_cal_id = if let Some(found) = existing {
                found.id.clone()
            } else {
                let default_color = match account.provider {
                    ProviderType::Naver => "#03C75A",
                    ProviderType::Apple => "#4285F4",
                    ProviderType::Samsung => "#034EA2",
                    _ => "#00ACC1",
                };
                let new_cal = Calendar {
                    id: format!("cal_remote_{}", uuid::Uuid::new_v4()),
                    account_id: Some(account.id.clone()),
                    name: format!("{} ({})", r_cal.name, account.name),
                    color_code: r_cal
                        .color_code
                        .unwrap_or_else(|| default_color.to_string()),
                    provider: account.provider,
                    enabled: true,
                    is_default: false,
                    remote_url: Some(r_cal.href.clone()),
                    ctag: r_cal.ctag.clone(),
                };
                db.save_calendar(&new_cal)?;
                new_cal.id
            };

            active_calendar_mappings.push((local_cal_id, r_cal.href));
        }

        let mut total_pushed = 0;
        let mut total_pulled = 0;

        for (local_cal_id, remote_href) in active_calendar_mappings {
            // Push Local Changes to Remote
            let pending_events = db.get_pending_sync_events(&local_cal_id)?;
            for mut ev in pending_events {
                match ev.sync_status {
                    SyncStatus::CreatedLocally => {
                        let uid = ev.remote_id.clone().unwrap_or_else(|| ev.id.clone());
                        let ics = ical::event_to_ics(&ev);
                        if let Ok(new_etag) =
                            client.upload_event(&remote_href, &uid, &ics, None).await
                        {
                            ev.remote_id = Some(uid);
                            ev.etag = new_etag;
                            ev.sync_status = SyncStatus::Synced;
                            db.save_event(&ev)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::UpdatedLocally => {
                        let uid = ev.remote_id.clone().unwrap_or_else(|| ev.id.clone());
                        let ics = ical::event_to_ics(&ev);
                        if let Ok(new_etag) = client
                            .upload_event(&remote_href, &uid, &ics, ev.etag.as_deref())
                            .await
                        {
                            ev.etag = new_etag;
                            ev.sync_status = SyncStatus::Synced;
                            db.save_event(&ev)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::DeletedLocally => {
                        let remote_ok = match ev.remote_id {
                            Some(ref r_id) => {
                                let event_href = if remote_href.ends_with('/') {
                                    format!("{}{}.ics", remote_href, r_id)
                                } else {
                                    format!("{}/{}.ics", remote_href, r_id)
                                };
                                client
                                    .delete_event(&event_href, ev.etag.as_deref())
                                    .await
                                    .is_ok()
                            }
                            None => true,
                        };
                        if remote_ok {
                            db.purge_event(&ev.id)?;
                            total_pushed += 1;
                        }
                    }
                    SyncStatus::Synced => {}
                }
            }

            // Pull Remote Changes from Server
            let remote_events = client
                .fetch_events(&remote_href)
                .await
                .with_context(|| format!("Failed to fetch events from {}", remote_href))?;

            let mut pulled_batch = Vec::new();
            for r_ev in remote_events {
                pulled_batch.extend(ical::ics_to_events(
                    &r_ev.ics_content,
                    &local_cal_id,
                    &r_ev.href,
                    r_ev.etag.as_deref(),
                ));
            }
            total_pulled += Self::upsert_pulled_events(db, &local_cal_id, pulled_batch)?;
        }

        Ok((total_pushed, total_pulled))
    }
}
