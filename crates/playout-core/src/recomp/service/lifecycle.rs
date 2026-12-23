// service.ts — start, stop, and what the rest of PlayOut tells the service.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use playout_shared::api::Unsubscribe;
use playout_shared::recomp::AddedRecompState;
use playout_shared::recomp_play::recomp_added_id;
use playout_shared::types::{Game, GameRecompInfo};
use tokio::task::JoinHandle;

use crate::recomp::match_::{match_game_to_title, recomp_info};

use super::{detach, matchable, message, st_read, st_update, Inner, DAY_MS};

/// While the start-up check has not reached every catalog, it is tried again this often.
const ONLINE_RETRY_MS: u64 = 2 * 60_000;
/// The longest wait between two of those checks.
const MAX_RETRY_MS: u64 = 60 * 60_000;
/// Checks that may fail while online before the daily check takes over.
const MAX_RETRY_FAILURES: u32 = 6;

impl Inner {
    pub(crate) fn recomp_for_game(&self, game: &Game) -> Option<Option<GameRecompInfo>> {
        if !self.base_loaded() {
            return None;
        }
        let (catalog, index, installed) = {
            let m = self.m.lock();
            (
                m.catalog.clone()?,
                m.index.clone()?,
                m.known_installed.clone(),
            )
        };
        let Some(title) = match_game_to_title(&matchable(game), &*catalog, &index) else {
            return Some(None);
        };
        let preferred = self.m.lock().known_preferred.get(&title.key).cloned();
        Some(Some(self.with_achievements(recomp_info(
            title,
            &installed,
            preferred.as_deref(),
            &self.now_iso(),
        ))))
    }

    fn online(&self) -> bool {
        match &self.deps.is_online {
            Some(online) => online(),
            None => true,
        }
    }

    /// `void cycle(revalidate).then(() => changed([]))`.
    fn cycle_soon(self: &Arc<Self>, revalidate: bool) {
        let me = self.clone();
        detach(async move {
            me.cycle(revalidate).await;
            me.changed(Vec::new());
        });
    }

    /// Follow the metadata cloud (PlayOut's list of recompilations, how far the adds got).
    fn follow_cloud(&self) {
        let Some(cloud) = &self.deps.cloud else {
            return;
        };
        let mut offs: Vec<Unsubscribe> = Vec::new();
        // PlayOut's list of recompilations changed (a download, the owner's publish): shown at once, and the adds it
        // carries now are tidied away.
        let weak = self.weak.clone();
        offs.push(cloud.on_cloud_recomps(Arc::new(move || {
            let Some(me) = weak.upgrade() else {
                return;
            };
            detach(async move {
                let taken: anyhow::Result<()> = async {
                    me.load_added().await;
                    me.compose();
                    me.tidy_added().await?;
                    me.rekey_installs().await?;
                    me.rematch().await;
                    me.changed(Vec::new());
                    Ok(())
                }
                .await;
                if let Err(err) = taken {
                    me.log()
                        .warn_with("recomp: could not take PlayOut's list in", &err);
                }
            });
        })));
        let weak = self.weak.clone();
        offs.push(cloud.on_recomp_delivered(Arc::new(
            move |id: &str,
                  state: AddedRecompState,
                  pr_url: Option<&str>,
                  refused: Option<&str>| {
                let Some(me) = weak.upgrade() else {
                    return;
                };
                let id = id.to_string();
                let pr_url = pr_url.map(str::to_string);
                let refused = refused.map(str::to_string);
                detach(async move {
                    if let Err(err) = me
                        .note_added_state(&id, state, pr_url.as_deref(), refused.as_deref())
                        .await
                    {
                        me.log().warn_with(
                            format!("recomp: {id}: could not note how far it got"),
                            &err,
                        );
                    }
                });
            },
        )));
        // Sending turned on: the adds made while it was off go now.
        let weak = self.weak.clone();
        offs.extend(cloud.on_sending_recomps(Arc::new(move || {
            let Some(me) = weak.upgrade() else {
                return;
            };
            detach(async move {
                me.load_added().await;
                me.send_waiting();
            });
        })));
        self.m.lock().unsubscribe.extend(offs);
    }

    pub(crate) fn start(&self) {
        if self.disposed() {
            return;
        }
        let Some(me) = self.arc() else {
            return;
        };
        {
            let me = me.clone();
            detach(async move {
                if let Err(err) = me.root().await {
                    me.log().error_with("recomp: no install folder", &err);
                }
            });
        }
        // An import PlayOut was closed in the middle of: finished or undone.
        {
            let me = me.clone();
            let recovering = me.importer().recover();
            detach(async move {
                if let Err(err) = recovering.await {
                    me.log()
                        .warn_with("recomp: could not check for an interrupted import", &err);
                }
            });
        }
        self.follow_cloud();
        // Adds waiting to be sent that the cloud's queue lost (an older PlayOut saved it meanwhile), and adds made
        // while sending was off: sent now.
        {
            let me = me.clone();
            detach(async move {
                me.load_added().await;
                me.send_waiting();
            });
        }
        let first = self.start_timer();
        self.m.lock().timers.push(first);
    }

    /// The first catalog load after `start_delay_ms`, then the daily ones and the start-up check's retries.
    fn start_timer(&self) -> JoinHandle<()> {
        let weak = self.weak.clone();
        let delay = Duration::from_millis(self.deps.start_delay_ms.unwrap_or(10_000));
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(me) = weak.upgrade().filter(|me| !me.disposed()) else {
                return;
            };
            // Online at start: ask the catalogs for new recompilations now (a cheap "not modified" when nothing
            // changed), not just when the cached copy is a day old.
            me.cycle_soon(me.online());
            let daily = me.daily_timer();
            let retry = me.retry_timer();
            let mut m = me.m.lock();
            if me.disposed() {
                daily.abort();
                retry.abort();
                return;
            }
            m.timers.push(daily);
            m.retry_timer = Some(retry);
        })
    }

    fn daily_timer(&self) -> JoinHandle<()> {
        let weak = self.weak.clone();
        let every = Duration::from_millis(self.deps.refresh_every_ms.unwrap_or(DAY_MS));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(me) = weak.upgrade() else {
                    return;
                };
                me.cycle_soon(true);
            }
        })
    }

    /// Offline at start, or no catalog could be reached: check again once the PC is online. Waiting for the PC to come
    /// online costs nothing; a check that fails while online waits twice as long the next time (up to an hour), and
    /// after six of those the daily check takes over.
    fn retry_timer(&self) -> JoinHandle<()> {
        let weak = self.weak.clone();
        let mut wait = self.deps.online_retry_ms.unwrap_or(ONLINE_RETRY_MS);
        tokio::spawn(async move {
            let mut failures: u32 = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let Some(me) = weak.upgrade() else {
                    return;
                };
                let done = || me.disposed() || me.m.lock().checked_online;
                if done() {
                    return;
                }
                let loading = me.m.lock().catalog_job.is_some();
                if !me.online() || loading {
                    continue;
                }
                match me.load_now(true).await {
                    Ok(_) => me.changed(Vec::new()),
                    Err(err) => me.log().warn_with("recomp: catalog check failed", &err),
                }
                if done() {
                    return;
                }
                failures += 1;
                if failures >= MAX_RETRY_FAILURES {
                    return;
                }
                wait = (wait * 2).min(MAX_RETRY_MS);
            }
        })
    }

    pub(crate) fn note_library_favorite(&self, game_id: &str) {
        let Some(game) = self.deps.library.get_game(game_id) else {
            return;
        };
        let (Some(id), Some(me)) = (recomp_added_id(&game), self.arc()) else {
            return;
        };
        let favorite = game.favorite;
        detach(async move {
            let kept: anyhow::Result<()> = async {
                let st = me.state().await?;
                if st_read(&st).await?.favorites.contains(&id) == favorite {
                    return Ok(());
                }
                st_update(&st, |mm| {
                    mm.favorites.retain(|x| *x != id);
                    if favorite {
                        mm.favorites.push(id.clone());
                    }
                })
                .await?;
                me.changed(vec![id.clone()]);
                Ok(())
            }
            .await;
            if let Err(err) = kept {
                me.log().warn(format!(
                    "recomp: {id}: could not keep its favourite ({})",
                    message(&err)
                ));
            }
        });
    }

    pub(crate) fn kick(&self) {
        if self.disposed() {
            return;
        }
        let mut m = self.m.lock();
        if m.catalog.is_none() {
            return;
        }
        if let Some(timer) = m.match_timer.take() {
            timer.abort();
        }
        let weak = self.weak.clone();
        let debounce = Duration::from_millis(self.deps.match_debounce_ms.unwrap_or(1500));
        m.match_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(debounce).await;
            if let Some(me) = weak.upgrade() {
                me.m.lock().match_timer = None;
                // A job of its own: the next kick's abort never stops a match under way.
                drop(me.rematch_job());
            }
        }));
    }

    pub(crate) fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        self.controller.cancel();
        let (timers, offs) = {
            let mut m = self.m.lock();
            let mut timers = std::mem::take(&mut m.timers);
            timers.extend(m.match_timer.take());
            timers.extend(m.retry_timer.take());
            (timers, std::mem::take(&mut m.unsubscribe))
        };
        for timer in timers {
            timer.abort();
        }
        for off in offs {
            off();
        }
    }
}
