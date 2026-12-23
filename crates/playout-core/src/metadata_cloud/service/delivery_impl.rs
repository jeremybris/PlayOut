//! MetadataCloudService, second part (port of `src/main/metadata-cloud/service.ts`): publishing or suggesting the
//! saved edits, the queue and its backoff, the recompilations added in the browser, and the owner's suggestions.
use super::*;

/// The message of a commit that applies a suggestion (given the game's title).
type CommitMessage<'a> = &'a (dyn Fn(&str) -> String + Send + Sync);

fn sent(state: AddedRecompState) -> RecompSendResult {
    RecompSendResult {
        state: Some(state),
        pr_url: None,
        refused: None,
    }
}

impl Inner {
    // --- edits: publish or suggest ---------------------------------------------------------------

    /// The library's edited hook: publish (owner) or suggest the fields the user just saved.
    pub(super) fn on_edited(
        self: &Arc<Self>,
        game: &Game,
        key: Option<&str>,
        change: &MetadataEditChange,
    ) -> BoxFuture<'static, ()> {
        let nothing = || futures::future::ready(()).boxed();
        let key = key.filter(|key| !key.is_empty());
        // A reset field leaves the game's waiting edit too: what the user withdrew is never sent later.
        // (clear_metadata_edit: `cleared` None = every field; set_metadata_edit: `cleared` = the fields it removed.)
        if let Some(key) = key {
            let everything = change.set.is_none() && change.cleared.is_none();
            if everything {
                self.prune_queue(key, None);
            } else if let Some(cleared) = change.cleared.as_deref().filter(|c| !c.is_empty()) {
                self.prune_queue(key, Some(cleared));
            }
        }
        let parsed = change
            .set
            .as_ref()
            .and_then(|set| serde_json::to_value(set).ok())
            .and_then(|set| safe_parse_metadata_edit(&set));
        // Removing a local edit only goes back to the cloud's value: nothing to send.
        let Some(mut fields) = parsed.map(|parsed| for_cloud(&parsed)) else {
            return nothing();
        };
        // An empty title is "no title edit" (it removes the override), never a value for the cloud.
        if fields
            .title
            .as_deref()
            .is_some_and(|title| js_trim(title).is_empty())
        {
            fields.title = None;
        }
        if fields.is_empty() {
            return nothing();
        }
        let title = game.title.clone();
        let Some(key) = key else {
            self.notice(
                MetadataCloudNoticeKind::Error,
                &title,
                t(
                    "mainMetadataCloud.noKey",
                    translate_vars! { "title" => &title },
                ),
            );
            return nothing();
        };
        if !self.is_owner() && !self.suggest_edits() {
            return nothing();
        }
        // The repository's check would refuse it (and leave the game out of all.json): say so now, keep it local.
        let unsafe_fields = unsafe_metadata_fields(&fields);
        if !unsafe_fields.is_empty() {
            let translate = translate();
            let names: Vec<String> = unsafe_fields
                .iter()
                .map(|f| metadata_field_label(*f, &translate))
                .collect();
            self.notice(
                MetadataCloudNoticeKind::Error,
                &title,
                t(
                    "mainMetadataCloud.unsafe",
                    translate_vars! { "title" => &title, "fields" => names.join(", ") },
                ),
            );
            return nothing();
        }
        // The edit is stored before it is sent (an older waiting edit of the same game goes along with it): a reset
        // or a newer save made while it is being sent then changes the stored copy, and what was sent is taken out of
        // it afterwards only where it still holds the value that went (remove_delivered).
        self.store(QueuedEdit {
            key: key.to_string(),
            title,
            fields,
            queued_at: iso(self.now()),
            attempts: 0,
            last_error: None,
        });
        self.emit_status();
        let this = self.clone();
        let key = key.to_string();
        // One delivery at a time (a flush and saves), so an older value can never land after a newer one.
        self.exclusive(async move {
            // Read it again: a reset may have withdrawn it, a flush may have sent it, a newer save may have changed
            // it.
            let stored = this
                .queue
                .read(|q| q.items.iter().find(|i| i.key == key).cloned());
            let Some(stored) = stored else {
                return;
            };
            if !this.is_owner() && !this.suggest_edits() {
                return;
            }
            // Backing off (the relay asked to wait): it stays queued without a request.
            let backing_off = this.backing_off();
            let delivery = if backing_off {
                Delivery::Retry(RetryDelivery {
                    message: this.waiting_text(),
                    waiting: true,
                    ..Default::default()
                })
            } else {
                this.deliver(&stored).await
            };
            match &delivery {
                Delivery::Retry(retry) => {
                    if !retry.waiting && retry.retry_after_ms.is_some() {
                        this.back_off(retry);
                    }
                }
                _ => this.delivered(),
            }
            this.after_delivery(&stored, delivery, true);
        })
    }

    /// Put an edit in the queue (merged with the game's waiting edit); the oldest go when more than MAX_QUEUED wait.
    fn store(&self, item: QueuedEdit) {
        let report = self.queue.read(|q| enqueue_edit_reporting(&q.items, item));
        self.queue.mutate(|q| q.items = report.items);
        for dropped in report.dropped {
            self.log.warn(format!(
                "metadata cloud: dropped the waiting edit of {} (more than {MAX_QUEUED} wait)",
                dropped.key
            ));
            self.notice(
                MetadataCloudNoticeKind::Error,
                &dropped.title,
                t(
                    "mainMetadataCloud.dropped",
                    translate_vars! { "title" => &dropped.title, "max" => MAX_QUEUED as i64 },
                ),
            );
        }
    }

    /// `task` in its place after every delivery before it. Only its place is taken here: the caller runs the future.
    fn chain<T: Send + 'static>(
        st: &mut State,
        task: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<'static, T> {
        let (finished, wait) = oneshot::channel::<()>();
        let before = std::mem::replace(&mut st.delivering, wait.map(|_| ()).boxed().shared());
        async move {
            before.await;
            let out = task.await;
            // The next delivery goes (also when this one failed: the sender is dropped either way).
            drop(finished);
            out
        }
        .boxed()
    }

    /// Run `task` after every delivery before it (saves and flushes go one at a time, in the order they were asked
    /// for). The task runs whether or not the returned future is awaited.
    fn exclusive<T: Send + 'static>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<'static, T> {
        let work = Self::chain(&mut self.state.lock(), task);
        let handle = spawn_awaited(work);
        async move {
            match handle.await {
                Ok(out) => out,
                Err(err) => match err.try_into_panic() {
                    Ok(panic) => crate::main_process::rethrow(panic),
                    // The runtime is shutting down: there is no result.
                    Err(_) => std::future::pending().await,
                },
            }
        }
        .boxed()
    }

    /// Take `fields` (all when None) out of `key`'s waiting edit.
    fn prune_queue(&self, key: &str, fields: Option<&[MetadataEditField]>) {
        if !self.queue.read(|q| q.items.iter().any(|i| i.key == key)) {
            return;
        }
        self.queue
            .mutate(|q| q.items = prune_queued(&q.items, key, fields));
        self.emit_status();
    }

    /// Try every waiting edit again (at start, hourly, when a relay or a token appears). Stops at the first edit that
    /// cannot go now (no relay, unreachable, 429 / 5xx, token refused: the rest would fail the same way) and backs
    /// off; `force` (a new relay or token) skips the backoff.
    pub(super) fn flush_queue(self: &Arc<Self>, force: bool) -> SharedUnit {
        let now = self.now();
        let mut st = self.state.lock();
        if let Some(flushing) = st.flushing.clone() {
            if !force {
                return flushing;
            }
            // A new token or relay while a flush still waits on its answer: once it is over (whatever backoff it
            // set), one forced flush more, so the new way is used at once. Several such calls share that one flush.
            if let Some(forced) = &st.forced_flush {
                return forced.clone();
            }
            let this = self.clone();
            let forced: SharedUnit = async move {
                flushing.await;
                this.state.lock().forced_flush = None;
                this.flush_queue(true).await;
            }
            .boxed()
            .shared();
            st.forced_flush = Some(forced.clone());
            drop(st);
            tokio::spawn(forced.clone());
            return forced;
        }
        if force {
            st.flush_not_before = 0;
            st.flush_failures = 0;
            st.queue_limit = None;
            if let Some(timer) = st.flush_timer.take() {
                timer.abort();
            }
        }
        if now < st.flush_not_before {
            return done();
        }
        let this = self.clone();
        let body = Self::chain(&mut st, async move { this.flush_body(force).await });
        let this = self.clone();
        let run: SharedUnit = async move {
            // `.finally`: the flush is over, however it ended.
            let _ = catch_panic_async(body).await;
            this.state.lock().flushing = None;
        }
        .boxed()
        .shared();
        st.flushing = Some(run.clone());
        drop(st);
        tokio::spawn(run.clone());
        run
    }

    /// Run a flush nobody waits for (TS: `void this.flushQueue()`) up to its first wait, now. In JS its work is a
    /// microtask, so it has looked at the queue before whoever awaits the method that started it goes on: an edit
    /// saved right after `start()` is sent by its own save, not by that flush. The rest goes on as a task.
    pub(super) fn start_flush(flush: &SharedUnit) {
        if flush.clone().now_or_never().is_none() {
            // Polled once more with a real waker: a wake that came during the poll above is never lost.
            tokio::spawn(flush.clone());
        }
    }

    async fn flush_body(self: &Arc<Self>, force: bool) {
        // A save that went before may have backed off.
        if !force && self.backing_off() {
            return;
        }
        let keys: Vec<String> = self
            .queue
            .read(|q| q.items.iter().map(|i| i.key.clone()).collect());
        for key in keys {
            if self.disposed() {
                return;
            }
            if !self.is_owner() && !self.suggest_edits() {
                return;
            }
            // Read it again: a save or a reset may have changed it while the one before was sent.
            let item = self
                .queue
                .read(|q| q.items.iter().find(|i| i.key == key).cloned());
            let Some(item) = item else {
                continue;
            };
            let delivery = self.deliver(&item).await;
            if let Delivery::Retry(retry) = &delivery {
                // Backed off first, so the status and the edit's note carry the next attempt.
                self.back_off(retry);
                self.after_delivery(&item, delivery, false);
                return;
            }
            // Something went: the service works, whatever stops this flush later starts its backoff afresh.
            self.delivered();
            self.after_delivery(&item, delivery, false);
        }
        // The recompilations added in the browser, after the edits, with the same backoff.
        let ids: Vec<String> = self
            .queue
            .read(|q| q.recomps.iter().map(|r| r.id.clone()).collect());
        for id in ids {
            if self.disposed() {
                return;
            }
            if !self.is_owner() && !self.suggest_edits() {
                return;
            }
            let item = self
                .queue
                .read(|q| q.recomps.iter().find(|r| r.id == id).cloned());
            let Some(item) = item else {
                continue;
            };
            let delivery = self.deliver_recomp(&item).await;
            if let RecompDelivery::Retry(retry) = &delivery {
                self.back_off(retry);
                self.after_recomp_delivery(&item, delivery, true);
                return;
            }
            self.delivered();
            self.after_recomp_delivery(&item, delivery, true);
        }
        self.delivered();
        self.state.lock().flush_not_before = 0;
        self.clear_flush_timer();
    }

    /// No flush for a while. The relay's rate limit (429 with a Retry-After) is not a failure: wait exactly as long
    /// as it asked (plus QUEUE_RATE_LIMIT_MARGIN_MS), never doubling. Anything else (unreachable, 5xx, token refused)
    /// doubles from QUEUE_RETRY_MS, or waits as long as the server asked if that is longer. Both are capped at
    /// QUEUE_BACKOFF_MAX_MS. A timer runs the flush when the wait is over.
    fn back_off(self: &Arc<Self>, delivery: &RetryDelivery) {
        let now = self.now();
        {
            let mut st = self.state.lock();
            let wait = match (delivery.limit, delivery.retry_after_ms) {
                (Some(limit), Some(retry_after)) => {
                    st.queue_limit = Some(limit);
                    retry_after.saturating_add(QUEUE_RATE_LIMIT_MARGIN_MS)
                }
                _ => {
                    st.queue_limit = None;
                    st.flush_failures += 1;
                    let doubling = QUEUE_RETRY_MS << (st.flush_failures - 1).min(16);
                    doubling.max(delivery.retry_after_ms.unwrap_or(0))
                }
            };
            st.flush_not_before = now + wait.min(QUEUE_BACKOFF_MAX_MS);
        }
        self.schedule_flush();
    }

    /// Whether the queue waits before it sends again (`now < flushNotBefore`).
    fn backing_off(&self) -> bool {
        let now = self.now();
        now < self.state.lock().flush_not_before
    }

    /// An edit went (or was answered for good): the backoff and the limit start afresh.
    fn delivered(&self) {
        let mut st = self.state.lock();
        st.flush_failures = 0;
        st.queue_limit = None;
    }

    /// One timer for flush_not_before (replacing any earlier one); a task, so it never keeps PlayOut running.
    fn schedule_flush(self: &Arc<Self>) {
        let now = self.now();
        let mut st = self.state.lock();
        if let Some(timer) = st.flush_timer.take() {
            timer.abort();
        }
        if st.disposed {
            return;
        }
        let delay = (st.flush_not_before - now).max(0) as u64;
        let weak = Arc::downgrade(self);
        st.flush_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let now = inner.now();
            let early = {
                let mut st = inner.state.lock();
                // This timer is over; its handle is dropped, not aborted (it is this task).
                st.flush_timer = None;
                if st.disposed {
                    return;
                }
                now < st.flush_not_before
            };
            // Woken a little early (clock changes): wait for the rest.
            if early {
                inner.schedule_flush();
            } else {
                drop(inner.flush_queue(false));
            }
        }));
    }

    pub(super) fn clear_flush_timer(&self) {
        if let Some(timer) = self.state.lock().flush_timer.take() {
            timer.abort();
        }
    }

    /// The note of an edit that waits without being sent (the queue backs off).
    fn waiting_text(&self) -> String {
        let queued = self.queue.read(|q| q.items.len()) as i64;
        let (not_before, limit) = {
            let st = self.state.lock();
            (st.flush_not_before, st.queue_limit)
        };
        if let Some(limit) = limit {
            return queue_limit_text(queued, limit, Some(&iso(not_before)), &translate());
        }
        let time = Local
            .timestamp_millis_opt(not_before)
            .single()
            .map(|date| playout_shared::metadata_cloud::locale_clock_time(&date, None))
            .unwrap_or_default();
        t(
            "mainMetadataCloud.retryAt",
            translate_vars! { "time" => time },
        )
    }

    fn after_delivery(&self, item: &QueuedEdit, delivery: Delivery, from_save: bool) {
        let owner = self.is_owner();
        let title = &item.title;
        match delivery {
            Delivery::Retry(retry) => {
                // It stays queued as it is now (a reset or a newer save made meanwhile is kept; never dropped for its
                // attempts or its age): only its attempts and error are noted.
                // Limited by the suggestion service (now or still): say so plainly, with when the rest go.
                let now = self.now();
                let limiting = {
                    let st = self.state.lock();
                    st.queue_limit.is_some() && now < st.flush_not_before
                };
                let limited = limiting.then(|| self.waiting_text());
                let attempts = item.attempts + 1;
                let last_error = utf16_prefix(limited.as_deref().unwrap_or(&retry.message), 500);
                if self
                    .queue
                    .read(|q| q.items.iter().any(|i| i.key == item.key))
                {
                    self.queue.mutate(|q| {
                        for waiting in q.items.iter_mut().filter(|i| i.key == item.key) {
                            waiting.attempts = attempts;
                            waiting.last_error = Some(last_error.clone());
                        }
                    });
                }
                if from_save {
                    let message = match &limited {
                        Some(note) => t(
                            "mainMetadataCloud.savedLimited",
                            translate_vars! { "title" => title, "note" => note },
                        ),
                        None if owner => t(
                            "mainMetadataCloud.savedOwner",
                            translate_vars! { "title" => title },
                        ),
                        None => t(
                            "mainMetadataCloud.savedNoRelay",
                            translate_vars! { "title" => title },
                        ),
                    };
                    self.notice(MetadataCloudNoticeKind::Queued, title, message);
                }
            }
            Delivery::Done { message } => {
                self.remove_delivered(item);
                let kind = if owner {
                    MetadataCloudNoticeKind::Published
                } else {
                    MetadataCloudNoticeKind::Suggested
                };
                self.notice(kind, title, message);
            }
            Delivery::Unchanged { message } => {
                self.remove_delivered(item);
                // A retried edit only reports what the user would want to know: that it went, or that it was
                // refused.
                if from_save {
                    self.notice(MetadataCloudNoticeKind::Unchanged, title, message);
                }
            }
            Delivery::Drop { message } => {
                self.remove_delivered(item);
                self.notice(MetadataCloudNoticeKind::Error, title, message);
            }
        }
        self.emit_status();
    }

    /// Take a delivered (or refused) edit out of the queue. A waiting edit of the same game that changed while it was
    /// being sent (a newer save) keeps only the fields that differ from what went.
    fn remove_delivered(&self, item: &QueuedEdit) {
        let waiting = self
            .queue
            .read(|q| q.items.iter().find(|i| i.key == item.key).cloned());
        let Some(waiting) = waiting else {
            return;
        };
        let sent: Vec<MetadataEditField> = METADATA_EDIT_FIELDS
            .iter()
            .copied()
            .filter(|f| {
                waiting.fields.has(*f)
                    && item.fields.has(*f)
                    && same_metadata_value(
                        waiting.fields.value(*f).as_ref(),
                        item.fields.value(*f).as_ref(),
                    )
            })
            .collect();
        self.queue
            .mutate(|q| q.items = prune_queued(&q.items, &item.key, Some(&sent)));
    }

    async fn deliver(self: &Arc<Self>, item: &QueuedEdit) -> Delivery {
        if self.is_owner() {
            self.publish(item).await
        } else {
            self.suggest(item).await
        }
    }

    /// Merge `fields` onto games/<key>.json on main (each field replaces the same field; `remove`'s fields are taken
    /// out) and write it with the sha it read: when someone changed it between the read and the write, it is read and
    /// merged again once. A GitHubError otherwise. Returns whether anything changed and the file's fields after it.
    async fn write_game_fields(
        &self,
        gh: &GitHubClient,
        key: &str,
        title: &str,
        fields: &MetadataEdit,
        message: Option<CommitMessage<'_>>,
        remove: &[MetadataEditField],
    ) -> anyhow::Result<(bool, MetadataEdit)> {
        let mut attempt = 0;
        loop {
            match self
                .write_game_fields_once(gh, key, title, fields, message, remove)
                .await
            {
                Ok(written) => return Ok(written),
                Err(err) => {
                    let status = github_status(&err);
                    // Someone else changed the file between the read and the write: read it again once.
                    if (status == 409 || status == 422) && attempt == 0 {
                        attempt += 1;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    async fn write_game_fields_once(
        &self,
        gh: &GitHubClient,
        key: &str,
        title: &str,
        fields: &MetadataEdit,
        message: Option<CommitMessage<'_>>,
        remove: &[MetadataEditField],
    ) -> anyhow::Result<(bool, MetadataEdit)> {
        let path = format!("games/{key}.json");
        let current = gh.read_file(&path, METADATA_REPO.branch).await?;
        // A broken file is replaced.
        let record: Map<String, Value> = match &current {
            Some(current) => match serde_json::from_str::<Value>(&current.text) {
                Ok(Value::Object(record)) => record,
                _ => Map::new(),
            },
            None => Map::new(),
        };
        let raw_fields = record.get("fields").unwrap_or(&Value::Null);
        let before = safe_parse_metadata_edit(raw_fields).unwrap_or_default();
        let mut after = merge_metadata_fields(Some(&before), fields);
        for f in remove {
            after.clear(*f);
        }
        if current.is_some()
            && diff_metadata_fields(Some(&before), Some(&after), &translate()).is_empty()
        {
            return Ok((false, after));
        }
        let updated_title = match &after.title {
            Some(title) => title.clone(),
            None => record
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| !title.is_empty())
                .unwrap_or(title)
                .to_string(),
        };
        let updated = json!({
            "key": key,
            "title": updated_title,
            "fields": Value::Object(keep_unknown_parts(raw_fields, &before, &after)),
            "updatedAt": iso(self.now()),
        });
        let commit = match message {
            Some(message) => message(&updated_title),
            None => format!(
                "{} {updated_title} ({key})",
                if current.is_some() { "Update" } else { "Add" }
            ),
        };
        gh.write_file(WriteFileOptions {
            path,
            branch: METADATA_REPO.branch.to_string(),
            text: format!("{}\n", serde_json::to_string_pretty(&updated)?),
            message: commit,
            sha: current.map(|current| current.sha),
        })
        .await?;
        Ok((true, after))
    }

    /// The token was refused (401) or may not write (403 / 404): noted in the configuration and shown.
    fn token_refused(&self, status: i64, err: &anyhow::Error) {
        let text = error_text(err);
        self.config.mutate(|c| {
            c.token_state = Some(if status == 401 {
                MetadataTokenState::Invalid
            } else {
                MetadataTokenState::NoAccess
            });
            c.token_error = Some(text);
        });
        self.emit_status();
    }

    /// Owner: merge the fields onto games/<key>.json on main and show the result at once (pending until all.json).
    async fn publish(self: &Arc<Self>, item: &QueuedEdit) -> Delivery {
        let Some(token) = self.owner_token().filter(|token| !token.is_empty()) else {
            return self.suggest(item).await;
        };
        let gh = self.client(&token);
        let written = self
            .write_game_fields(&gh, &item.key, &item.title, &item.fields, None, &[])
            .await;
        match written {
            Ok((changed, after)) => {
                self.add_pending(&item.key, &after);
                if changed {
                    Delivery::Done {
                        message: t(
                            "mainMetadataCloud.published",
                            translate_vars! { "title" => &item.title },
                        ),
                    }
                } else {
                    Delivery::Unchanged {
                        message: t(
                            "mainMetadataCloud.unchanged",
                            translate_vars! { "title" => &item.title },
                        ),
                    }
                }
            }
            Err(err) => {
                let status = github_status(&err);
                if status == 401 || status == 403 || status == 404 {
                    self.token_refused(status, &err);
                    return Delivery::Retry(RetryDelivery {
                        message: t(
                            "mainMetadataCloud.tokenRefusedPublish",
                            translate_vars! { "title" => &item.title, "error" => error_text(&err) },
                        ),
                        ..Default::default()
                    });
                }
                if status == 0 || status == 409 || status == 422 || status == 429 || status >= 500 {
                    return Delivery::Retry(RetryDelivery {
                        message: error_text(&err),
                        ..Default::default()
                    });
                }
                Delivery::Drop {
                    message: t(
                        "mainMetadataCloud.publishFailed",
                        translate_vars! { "title" => &item.title, "error" => error_text(&err) },
                    ),
                }
            }
        }
    }

    /// One POST of JSON to the relay (30 s for the answer and its body); the error says why it could not be reached.
    async fn post_to_relay(
        &self,
        url: String,
        body: Value,
    ) -> Result<(FetchResponse, RelayBody), RetryDelivery> {
        let mut headers: IndexMap<String, String> = IndexMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        headers.insert("User-Agent".to_string(), "PlayOut".to_string());
        let deadline = Instant::now() + Duration::from_millis(30_000);
        let posting = (self.do_fetch)(FetchRequest {
            url,
            method: "POST".to_string(),
            headers,
            body: Some(body.to_string()),
        });
        let mut res = match within(deadline, posting).await {
            Ok(res) => res,
            Err(err) => {
                return Err(RetryDelivery {
                    message: t(
                        "mainMetadataCloud.relayUnreachable",
                        translate_vars! { "error" => error_text(&err) },
                    ),
                    ..Default::default()
                })
            }
        };
        let body = relay_body(&mut res, deadline).await;
        Ok((res, body))
    }

    /// The relay answered something that is neither a yes nor a refusal: it waits. A 429 says how long (Retry-After)
    /// and names the limit it hit (relay_limit).
    fn relay_retry(&self, res: &FetchResponse, body: &RelayBody) -> RetryDelivery {
        let limited = res.status == 429;
        RetryDelivery {
            message: body.error.clone().unwrap_or_else(|| {
                t(
                    "mainMetadataCloud.relayAnswered",
                    translate_vars! { "status" => i64::from(res.status) },
                )
            }),
            retry_after_ms: if limited {
                retry_after_ms(res, self.now())
            } else {
                None
            },
            limit: limited.then(|| relay_limit(body.error.as_deref().unwrap_or(""))),
            waiting: false,
        }
    }

    /// Anyone else: send the fields to the relay, which opens a pull request for the owner.
    async fn suggest(&self, item: &QueuedEdit) -> Delivery {
        let relay = self.relay_url();
        if relay.is_empty() {
            return Delivery::Retry(RetryDelivery {
                message: t_main("mainMetadataCloud.noRelay", None),
                ..Default::default()
            });
        }
        let body = json!({
            "key": item.key,
            "title": utf16_prefix(&item.title, 300),
            "fields": item.fields,
            "appVersion": self.app_version,
            "clientId": self.config.read(|c| c.client_id.clone()),
        });
        let (res, body) = match self.post_to_relay(format!("{relay}/suggest"), body).await {
            Ok(answer) => answer,
            Err(retry) => return Delivery::Retry(retry),
        };
        if res.ok() && body.ok {
            return Delivery::Done {
                message: t(
                    "mainMetadataCloud.suggested",
                    translate_vars! { "title" => &item.title },
                ),
            };
        }
        if res.status == 409 {
            return Delivery::Unchanged {
                message: t(
                    "mainMetadataCloud.unchanged",
                    translate_vars! { "title" => &item.title },
                ),
            };
        }
        if res.status == 400 || res.status == 413 || res.status == 415 {
            let error = body.error.clone().unwrap_or_else(|| res.status.to_string());
            return Delivery::Drop {
                message: t(
                    "mainMetadataCloud.suggestionRefused",
                    translate_vars! { "title" => &item.title, "error" => error },
                ),
            };
        }
        Delivery::Retry(self.relay_retry(&res, &body))
    }

    // --- recompilations added in the browser ------------------------------------------------------

    pub(super) fn has_queued(&self) -> bool {
        self.queue
            .read(|q| !q.items.is_empty() || !q.recomps.is_empty())
    }

    /// PlayOut's list of recompilations: all.json's `recomps`, with the owner's publishes it does not carry yet.
    pub(super) fn cloud_recomps(&self) -> Vec<CloudRecomp> {
        self.cache.read(|c| {
            let mut list: Vec<CloudRecomp> = c.recomps.clone().unwrap_or_default();
            for p in c
                .pending_recomps
                .iter()
                .flat_map(|pending| pending.values())
            {
                if !list.iter().any(|r| r.id == p.recomp.id) {
                    list.push(p.recomp.clone());
                }
            }
            list
        })
    }

    /// Tell the listeners when cloud_recomps() is no longer `before`.
    pub(super) fn recomps_changed(&self, before: &[CloudRecomp]) {
        if self.cloud_recomps() == before {
            return;
        }
        let listeners: Vec<PlainListener> = self
            .state
            .lock()
            .recomp_listeners
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            self.call_listener(|| listener());
        }
    }

    /// Whether an added recompilation is sent at all: by the owner, or while Suggest my edits is on.
    pub(super) fn sends_recomps(&self) -> bool {
        self.is_owner() || self.suggest_edits()
    }

    pub(super) fn submit_recomp(
        self: &Arc<Self>,
        input: SubmitRecompOptions,
    ) -> BoxFuture<'static, RecompSendResult> {
        if !self.sends_recomps() {
            return futures::future::ready(sent(AddedRecompState::Local)).boxed();
        }
        // Read as the queue file is read: text the metadata repository's check would refuse is never sent or
        // written.
        let mut raw = json!({
            "id": input.id,
            "repo": input.repo,
            "game": input.game,
            "systemId": input.system_id,
            "queuedAt": iso(self.now()),
            "attempts": 0,
        });
        if let Some(blurb) = input.blurb.as_deref().filter(|blurb| !blurb.is_empty()) {
            raw["blurb"] = Value::String(blurb.to_string());
        }
        let item = parse_queued_recomp(&raw).filter(|item| item.game == js_trim(&input.game));
        let Some(item) = item else {
            let refused = t_main("mainMetadataCloud.recompNotSendable", None);
            self.log.warn(format!(
                "metadata cloud: {} was not sent ({refused})",
                input.repo
            ));
            return futures::future::ready(RecompSendResult {
                state: Some(AddedRecompState::Local),
                pr_url: None,
                refused: Some(refused),
            })
            .boxed();
        };
        let id = item.id.clone();
        self.queue.mutate(|q| {
            q.recomps.retain(|r| r.id != item.id);
            q.recomps.push(item);
            let over = q.recomps.len().saturating_sub(MAX_QUEUED);
            q.recomps.drain(..over);
        });
        let this = self.clone();
        self.exclusive(async move {
            let stored = this
                .queue
                .read(|q| q.recomps.iter().find(|r| r.id == id).cloned());
            // Withdrawn meanwhile (Remove), or a flush sent it already (it told the listeners): nothing to note.
            let Some(stored) = stored else {
                return RecompSendResult {
                    state: None,
                    pr_url: None,
                    refused: None,
                };
            };
            if !this.sends_recomps() {
                return sent(AddedRecompState::Queued);
            }
            let backing_off = this.backing_off();
            let delivery = if backing_off {
                RecompDelivery::Retry(RetryDelivery {
                    message: this.waiting_text(),
                    waiting: true,
                    ..Default::default()
                })
            } else {
                this.deliver_recomp(&stored).await
            };
            match &delivery {
                RecompDelivery::Retry(retry) => {
                    if !retry.waiting && retry.retry_after_ms.is_some() {
                        this.back_off(retry);
                    }
                }
                _ => this.delivered(),
            }
            this.after_recomp_delivery(&stored, delivery, false)
        })
    }

    /// What became of a delivery: the queue, the listeners (`tell`), and the state for the caller.
    fn after_recomp_delivery(
        &self,
        item: &QueuedRecomp,
        delivery: RecompDelivery,
        tell: bool,
    ) -> RecompSendResult {
        if let RecompDelivery::Retry(retry) = &delivery {
            if self
                .queue
                .read(|q| q.recomps.iter().any(|r| r.id == item.id))
            {
                let last_error = utf16_prefix(&retry.message, 500);
                self.queue.mutate(|q| {
                    for waiting in q.recomps.iter_mut().filter(|r| r.id == item.id) {
                        waiting.attempts += 1;
                        waiting.last_error = Some(last_error.clone());
                    }
                });
            }
            return sent(AddedRecompState::Queued);
        }
        self.queue.mutate(|q| q.recomps.retain(|r| r.id != item.id));
        let out = match &delivery {
            RecompDelivery::Drop { message } => {
                self.log.warn(format!(
                    "metadata cloud: {} was refused ({message})",
                    item.repo
                ));
                RecompSendResult {
                    state: Some(AddedRecompState::Local),
                    pr_url: None,
                    refused: Some(utf16_prefix(message, 300)),
                }
            }
            RecompDelivery::Suggested { pr_url } => RecompSendResult {
                state: Some(AddedRecompState::Suggested),
                pr_url: pr_url.clone().filter(|url| !url.is_empty()),
                refused: None,
            },
            _ => sent(AddedRecompState::Published),
        };
        if tell {
            let listeners: Vec<DeliveredListener> = self
                .state
                .lock()
                .recomp_delivered
                .iter()
                .map(|(_, listener)| listener.clone())
                .collect();
            let state = out.state.unwrap_or(AddedRecompState::Published);
            for listener in listeners {
                self.call_listener(|| {
                    listener(
                        &item.id,
                        state,
                        out.pr_url.as_deref(),
                        out.refused.as_deref(),
                    )
                });
            }
        }
        out
    }

    async fn deliver_recomp(self: &Arc<Self>, item: &QueuedRecomp) -> RecompDelivery {
        // Never written or sent unless it reads back as a valid record (the owner's write goes to main unchecked).
        let valid = serde_json::to_value(item)
            .ok()
            .and_then(|raw| parse_queued_recomp(&raw))
            .filter(|valid| valid.game == item.game && valid.blurb == item.blurb);
        if valid.is_none() {
            return RecompDelivery::Drop {
                message: t_main("mainMetadataCloud.recompNotSendable", None),
            };
        }
        if self.is_owner() {
            self.publish_recomp(item).await
        } else {
            self.suggest_recomp(item).await
        }
    }

    /// Owner: write recomps/<owner>__<repo>.json on main (one there already is left as it is).
    async fn publish_recomp(self: &Arc<Self>, item: &QueuedRecomp) -> RecompDelivery {
        let Some(token) = self.owner_token().filter(|token| !token.is_empty()) else {
            return self.suggest_recomp(item).await;
        };
        let gh = self.client(&token);
        let path = recomp_file_path(&item.repo);
        let at = iso(self.now());
        let recomp = CloudRecomp {
            id: item.id.clone(),
            repo: item.repo.clone(),
            repo_url: format!("https://github.com/{}", item.repo),
            game: item.game.clone(),
            system_id: item.system_id.clone(),
            blurb: item.blurb.clone().unwrap_or_default(),
            added_at: Some(at.clone()),
        };
        let written: anyhow::Result<RecompDelivery> = async {
            if gh.read_file(&path, METADATA_REPO.branch).await?.is_some() {
                return Ok(RecompDelivery::Listed);
            }
            let mut record: Map<String, Value> = Map::new();
            record.insert("id".to_string(), json!(recomp.id));
            record.insert("repo".to_string(), json!(recomp.repo));
            record.insert("repoUrl".to_string(), json!(recomp.repo_url));
            record.insert("game".to_string(), json!(recomp.game));
            record.insert("systemId".to_string(), json!(recomp.system_id));
            if !recomp.blurb.is_empty() {
                record.insert("blurb".to_string(), json!(recomp.blurb));
            }
            record.insert("addedAt".to_string(), json!(at));
            record.insert("updatedAt".to_string(), json!(at));
            gh.write_file(WriteFileOptions {
                path: path.clone(),
                branch: METADATA_REPO.branch.to_string(),
                text: format!(
                    "{}\n",
                    serde_json::to_string_pretty(&Value::Object(record))?
                ),
                message: format!("Add recompilation {} ({})", item.repo, item.game),
                sha: None,
            })
            .await?;
            self.add_pending_recomp(PendingRecomp {
                recomp: recomp.clone(),
                at: at.clone(),
            });
            Ok(RecompDelivery::Published)
        }
        .await;
        match written {
            Ok(delivery) => delivery,
            Err(err) => {
                let status = github_status(&err);
                if status == 401 || status == 403 || status == 404 {
                    self.token_refused(status, &err);
                    return RecompDelivery::Retry(RetryDelivery {
                        message: error_text(&err),
                        ..Default::default()
                    });
                }
                if status == 0 || status == 409 || status == 422 || status == 429 || status >= 500 {
                    return RecompDelivery::Retry(RetryDelivery {
                        message: error_text(&err),
                        ..Default::default()
                    });
                }
                RecompDelivery::Drop {
                    message: error_text(&err),
                }
            }
        }
    }

    /// An owner publish shows at once and stays laid over all.json until a download carries it.
    fn add_pending_recomp(self: &Arc<Self>, p: PendingRecomp) {
        let before = self.cloud_recomps();
        self.cache.mutate(|c| {
            c.pending_recomps
                .get_or_insert_with(IndexMap::new)
                .insert(p.recomp.id.clone(), p);
        });
        self.recomps_changed(&before);
        let syncing = self.state.lock().syncing.is_some();
        if !syncing {
            self.schedule(PENDING_RECHECK_MS);
        }
    }

    /// After a download: an owner publish all.json carries is done; one an all.json built well after it does not
    /// carry was taken out since; one older than PENDING_MAX_MS is given up. The rest stays laid over all.json.
    ///
    /// PORT-NOTE: TS passed all.json's generatedAt in; it is what the cache holds at every call, so it is read from
    /// the cache here.
    pub(super) fn settle_pending_recomps(&self) {
        let now = self.now();
        let keep = self.cache.read(|c| {
            let pending = c.pending_recomps.as_ref()?;
            let built = c
                .generated_at
                .as_deref()
                .filter(|text| !text.is_empty())
                .and_then(date_parse_ms);
            let carried = |id: &str| c.recomps.iter().flatten().any(|r| r.id == id);
            let mut keep: IndexMap<String, PendingRecomp> = IndexMap::new();
            for (id, p) in pending {
                let at = date_parse_ms(&p.at);
                if carried(id) {
                    continue;
                }
                if let (Some(built), Some(at)) = (built, at) {
                    if built > at + PENDING_BUILD_MARGIN_MS {
                        continue;
                    }
                }
                match at {
                    Some(at) if now - at <= PENDING_MAX_MS => {}
                    _ => continue,
                }
                keep.insert(id.clone(), p.clone());
            }
            if keep.len() == pending.len() {
                return None;
            }
            Some(keep)
        });
        let Some(keep) = keep else {
            return;
        };
        self.cache.mutate(|c| {
            c.pending_recomps = if keep.is_empty() { None } else { Some(keep) };
        });
    }

    /// Anyone else: send the recompilation to the relay's /suggest-recomp, which opens a pull request.
    async fn suggest_recomp(&self, item: &QueuedRecomp) -> RecompDelivery {
        let relay = self.relay_url();
        if relay.is_empty() {
            return RecompDelivery::Retry(RetryDelivery {
                message: t_main("mainMetadataCloud.noRelay", None),
                ..Default::default()
            });
        }
        let mut body: Map<String, Value> = Map::new();
        body.insert(
            "url".to_string(),
            json!(format!("https://github.com/{}", item.repo)),
        );
        body.insert("game".to_string(), json!(item.game));
        body.insert("systemId".to_string(), json!(item.system_id));
        if let Some(blurb) = item.blurb.as_deref().filter(|blurb| !blurb.is_empty()) {
            body.insert("blurb".to_string(), json!(blurb));
        }
        body.insert("appVersion".to_string(), json!(self.app_version));
        body.insert(
            "clientId".to_string(),
            json!(self.config.read(|c| c.client_id.clone())),
        );
        let (res, body) = match self
            .post_to_relay(format!("{relay}/suggest-recomp"), Value::Object(body))
            .await
        {
            Ok(answer) => answer,
            Err(retry) => return RecompDelivery::Retry(retry),
        };
        if res.ok() && body.ok {
            return RecompDelivery::Suggested {
                pr_url: body.pr_url.clone().filter(|url| is_github_url(url)),
            };
        }
        // PlayOut lists it already.
        if res.status == 409 {
            return RecompDelivery::Listed;
        }
        if res.status == 400 || res.status == 413 || res.status == 415 {
            return RecompDelivery::Drop {
                message: body.error.clone().unwrap_or_else(|| res.status.to_string()),
            };
        }
        // Anything else waits, 404 too: a relay from before /suggest-recomp keeps it queued until the relay is
        // updated.
        RecompDelivery::Retry(self.relay_retry(&res, &body))
    }

    // --- owner: suggestions -----------------------------------------------------------------------

    /// The open pull requests labelled 'suggestion', each with its fields' cloud value -> suggested value.
    pub(super) async fn suggestions(&self) -> anyhow::Result<Vec<MetadataSuggestion>> {
        let gh = self.owner_client()?;
        let pulls = gh.open_pull_requests(SUGGESTION_LABEL).await?;
        let mut out: Vec<MetadataSuggestion> = Vec::new();
        for pr in pulls.iter().take(50) {
            let base = MetadataSuggestion {
                number: pr.number,
                url: pr.url.clone(),
                title: pr.title.clone(),
                key: None,
                game_title: without_suggestion_prefix(&pr.title),
                created_at: pr.created_at.clone(),
                head_sha: pr.head_sha.clone(),
                changes: Vec::new(),
                error: None,
            };
            match self.suggestion_of(&gh, pr, &base).await {
                Ok(suggestion) => out.push(suggestion),
                Err(err) => out.push(MetadataSuggestion {
                    error: Some(error_text(&err)),
                    ..base
                }),
            }
        }
        Ok(out)
    }

    /// One suggestion's changes, read from GitHub (`base`: what is known of it from the list).
    async fn suggestion_of(
        &self,
        gh: &GitHubClient,
        pr: &PullRequestInfo,
        base: &MetadataSuggestion,
    ) -> anyhow::Result<MetadataSuggestion> {
        let files = gh.pull_request_files(pr.number).await?;
        let key = match files.as_slice() {
            [only] => GAME_FILE_RE
                .captures(only)
                .map(|found| found[1].to_string()),
            _ => None,
        };
        let (Some(key), Some(path)) = (key, files.first()) else {
            return Ok(MetadataSuggestion {
                error: Some(t_main("mainMetadataCloud.otherFiles", None)),
                ..base.clone()
            });
        };
        let (now, next, from) = futures::try_join!(
            gh.read_file(path, METADATA_REPO.branch),
            gh.read_file(path, &pr.head_sha),
            self.suggestion_base(gh, path, pr),
        )?;
        let Some(suggested) = parse_game_file(next.as_ref().map(|file| file.text.as_str())) else {
            return Ok(MetadataSuggestion {
                key: Some(key),
                error: Some(t_main("mainMetadataCloud.invalidFile", None)),
                ..base.clone()
            });
        };
        // What approving writes (the merge and its fallback alike): the fields the head changes against its base,
        // each shown from main's current value; a field main already has at the suggested value is left out.
        let current = parse_game_file(now.as_ref().map(|file| file.text.as_str()))
            .map(|file| file.fields)
            .unwrap_or_default();
        let (set, removed) = suggestion_delta(&from, &suggested.fields);
        let fields: Vec<MetadataEditField> = set
            .fields()
            .into_iter()
            .chain(removed)
            .filter(|f| {
                !same_metadata_value(
                    current.value(*f).as_ref(),
                    suggested.fields.value(*f).as_ref(),
                )
            })
            .collect();
        Ok(MetadataSuggestion {
            key: Some(key),
            game_title: suggested
                .title
                .clone()
                .unwrap_or_else(|| base.game_title.clone()),
            changes: diff_metadata_fields(
                Some(&pick(&current, &fields)),
                Some(&pick(&suggested.fields, &fields)),
                &translate(),
            ),
            ..base.clone()
        })
    }

    /// Approve or reject (close, and delete the relay's branch) one suggestion. `reviewed_sha`: the head the owner
    /// reviewed (MetadataSuggestion.head_sha), required to approve; refused when the pull request moved on since.
    pub(super) async fn resolve_suggestion(
        self: &Arc<Self>,
        number: i64,
        action: MetadataSuggestionAction,
        reviewed_sha: Option<&str>,
    ) -> anyhow::Result<()> {
        let reviewed_sha = reviewed_sha.filter(|sha| !sha.is_empty());
        let approve = action == MetadataSuggestionAction::Approve;
        if approve && reviewed_sha.is_none() {
            anyhow::bail!(t(
                "mainMetadataCloud.reviewedOnly",
                translate_vars! { "number" => number },
            ));
        }
        let gh = self.owner_client()?;
        let pr = gh.pull_request(number).await?;
        if !pr.labels.iter().any(|label| label == SUGGESTION_LABEL) {
            anyhow::bail!(t(
                "mainMetadataCloud.notSuggestion",
                translate_vars! { "number" => number },
            ));
        }
        match reviewed_sha {
            Some(reviewed_sha) if approve => self.approve(&gh, &pr, reviewed_sha).await?,
            _ => {
                gh.close_pull_request(number).await?;
                self.delete_suggestion_branch(&gh, &pr).await;
            }
        }
        self.emit_status();
        Ok(())
    }

    /// The game file's fields at the pull request's base (none when it had none there, or no base is known).
    async fn suggestion_base(
        &self,
        gh: &GitHubClient,
        path: &str,
        pr: &PullRequestInfo,
    ) -> anyhow::Result<MetadataEdit> {
        if pr.base_sha.is_empty() {
            return Ok(MetadataEdit::default());
        }
        let file = gh.read_file(path, &pr.base_sha).await?;
        Ok(
            parse_game_file(file.as_ref().map(|file| file.text.as_str()))
                .map(|file| file.fields)
                .unwrap_or_default(),
        )
    }

    async fn delete_suggestion_branch(&self, gh: &GitHubClient, pr: &PullRequestInfo) {
        if !pr.head_in_repo || !pr.head_ref.starts_with("suggest/") {
            return;
        }
        if let Err(err) = gh.delete_branch(&pr.head_ref).await {
            self.log.warn(format!(
                "metadata cloud: could not delete {} ({})",
                pr.head_ref,
                error_text(&err)
            ));
        }
    }

    /// Approve: check the pull request as it is now (one games/<key>.json, valid and accepted by the repository's
    /// check, at the head it merges), then squash-merge exactly that head. When it cannot be merged as it is (an
    /// approval or publish of the same game since it was opened), the fields it changes are merged onto main's
    /// current file instead, and it is closed with a comment.
    async fn approve(
        self: &Arc<Self>,
        gh: &GitHubClient,
        pr: &PullRequestInfo,
        reviewed_sha: &str,
    ) -> anyhow::Result<()> {
        let number = pr.number;
        let changed = || {
            anyhow::anyhow!(t(
                "mainMetadataCloud.changedAfterReview",
                translate_vars! { "number" => number },
            ))
        };
        if reviewed_sha != pr.head_sha {
            return Err(changed());
        }
        let files = gh.pull_request_files(number).await?;
        let key = match files.as_slice() {
            [only] => GAME_FILE_RE
                .captures(only)
                .map(|found| found[1].to_string()),
            _ => None,
        };
        let (Some(key), Some(path)) = (key, files.first()) else {
            anyhow::bail!(t(
                "mainMetadataCloud.prOtherFiles",
                translate_vars! { "number" => number },
            ));
        };
        // The file list is the head's at the time it was read: it must still be the head checked and merged below.
        if gh.pull_request(number).await?.head_sha != pr.head_sha {
            return Err(changed());
        }
        let head = gh.read_file(path, &pr.head_sha).await?;
        let suggested =
            parse_game_file(head.as_ref().map(|file| file.text.as_str())).filter(|file| {
                !file.fields.is_empty()
                    && file
                        .key
                        .as_ref()
                        .is_none_or(|named| named.as_str() == Some(key.as_str()))
            });
        let Some(suggested) = suggested else {
            anyhow::bail!(t(
                "mainMetadataCloud.prInvalidFile",
                translate_vars! { "number" => number },
            ));
        };
        let unsafe_fields = unsafe_metadata_fields(&suggested.fields);
        if !unsafe_fields.is_empty() {
            let translate = translate();
            let names: Vec<String> = unsafe_fields
                .iter()
                .map(|f| metadata_field_label(*f, &translate))
                .collect();
            anyhow::bail!(t(
                "mainMetadataCloud.prUnsafe",
                translate_vars! { "number" => number, "fields" => names.join(", ") },
            ));
        }
        match gh.merge_pull_request(number, &pr.head_sha, &pr.title).await {
            Ok(()) => {
                // Show it at once; all.json follows.
                self.add_pending(&key, &suggested.fields);
                return Ok(());
            }
            Err(err) => {
                if !matches!(github_status(&err), 405 | 409) {
                    return Err(err);
                }
            }
        }
        // Not mergeable as it is: apply what it changes (its head against its base) onto main's current file.
        // A field it sets to another value is set; a field its base has and its head no longer has is removed.
        let base = self.suggestion_base(gh, path, pr).await?;
        let (delta, removed) = suggestion_delta(&base, &suggested.fields);
        let mut applied = false;
        if !delta.is_empty() || !removed.is_empty() {
            let title = suggested
                .title
                .clone()
                .unwrap_or_else(|| without_suggestion_prefix(&pr.title));
            let message = |title: &str| format!("Apply suggestion #{number}: {title} ({key})");
            let (wrote, after) = self
                .write_game_fields(gh, &key, &title, &delta, Some(&message), &removed)
                .await?;
            applied = wrote;
            self.add_pending(&key, &after);
        }
        let comment = if applied {
            format!(
                "Approved in PlayOut: its changes were applied onto the current games/{key}.json (it could not be merged as it was)."
            )
        } else {
            "Approved in PlayOut: main already has these values.".to_string()
        };
        if let Err(err) = gh.comment_on_pull_request(number, &comment).await {
            self.log.warn(format!(
                "metadata cloud: could not comment on #{number} ({})",
                error_text(&err)
            ));
        }
        gh.close_pull_request(number).await?;
        self.delete_suggestion_branch(gh, pr).await;
        Ok(())
    }
}
