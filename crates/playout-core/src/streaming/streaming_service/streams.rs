//! Moonlight: pairing it with the hosts, and the stream this PC plays from one.

use super::*;

/// The stream the user started (one at a time).
pub(super) struct ActiveStream {
    /// The game's id on the host, to match the host's launch failure.
    pub host_game_id: String,
    pub now: Mutex<ActiveStreamNow>,
}

pub(super) struct ActiveStreamNow {
    pub session: StreamSession,
    pub cancelled: bool,
    pub conn: Option<Arc<dyn HostConnection>>,
    pub child: Option<MoonlightChild>,
    /// Moonlight's pair window while the stream is in its pairing step: Stop closes it.
    pub pair_child: Option<MoonlightChild>,
    pub minimized: bool,
    pub timer: Timer,
    /// The host's warning that its stream ports are not forwarded: added to Moonlight's failure.
    pub warning: Option<String>,
}

impl ActiveStream {
    fn cancelled(&self) -> bool {
        self.now.lock().cancelled
    }

    /// Stopped by the user, or PlayOut quits: its windows close.
    pub fn kill_pair_window(&self) {
        if let Some(child) = self.now.lock().pair_child.clone() {
            kill_running(&child);
        }
    }

    pub fn kill_window(&self) {
        if let Some(child) = self.now.lock().child.clone() {
            kill_running(&child);
        }
    }
}

fn kill_running(child: &MoonlightChild) {
    if !child.has_exited() {
        child.kill();
    }
}

/// Which computer a game is streamed from, and its id there.
struct StreamTarget {
    host: StoredHost,
    host_game_id: String,
}

/// The last 4000 characters of Moonlight's log.
fn keep_tail(tail: &mut String) {
    let mut over = tail.encode_utf16().count().saturating_sub(4000);
    let mut from = 0;
    for c in tail.chars() {
        if over == 0 {
            break;
        }
        over = over.saturating_sub(c.len_utf16());
        from += c.len_utf8();
    }
    tail.drain(..from);
}

/// The last line of Moonlight's log that says what went wrong, for the error toast.
fn moonlight_failure(tail: &str, code: Option<i32>) -> String {
    static WRONG: LazyLock<Regex> = LazyLock::new(|| re("(?i)error|fail|could not|unable"));
    let line = tail
        .split('\n')
        .rev()
        .map(js_trim)
        .find(|l| !l.is_empty() && WRONG.is_match(l));
    match (line, code) {
        (Some(line), _) => {
            tr!("mainStreaming.stream.moonlightClosed", "line" => js_slice(line, 300))
        }
        (None, Some(code)) => {
            tr!("mainStreaming.stream.moonlightClosedEarlyCode", "code" => i64::from(code))
        }
        (None, None) => tr!("mainStreaming.stream.moonlightClosedEarly"),
    }
}

impl Inner {
    async fn ensure_moonlight(&self) -> anyhow::Result<()> {
        self.moonlight.ensure_installed(None).await.map(|_| ())
    }

    /// Pair Moonlight with the host's Sunshine. Never the user's PIN: a fresh one, which Moonlight's pair window uses
    /// and the host approves on Sunshine (the request carrying it is authenticated with this PC's token).
    async fn pair_moonlight(
        &self,
        conn: &Arc<dyn HostConnection>,
        address: &str,
        on_child: impl FnOnce(&MoonlightChild) + Send,
    ) -> anyhow::Result<()> {
        let pin = (self.io.new_pin)();
        let MoonlightPairing { child, done } = self.moonlight.pair(address, &pin).await?;
        on_child(&child);
        // On its own: a pair window that closes first does not take the request back.
        let asked = spawn_awaited({
            let conn = conn.clone();
            async move { conn.moonlight_pair(Some(&pin)).await }
        });
        let result = tokio::select! {
            biased;
            answer = asked => answer.map_err(anyhow::Error::from).and_then(|answer| answer),
            () = done => Ok(MoonlightPairAnswer {
                ok: false,
                error: Some(tr!("mainStreaming.pair.moonlightClosed")),
            }),
        };
        // The pair window waits for a click once it is done; the host's answer is the result. Close it the way its
        // close button does, after a moment: Moonlight only writes the pairing to its settings on a clean exit.
        if !child.has_exited() {
            (self.io.sleep)(PAIR_SETTLE_MS).await;
            self.moonlight.close_window(&child, None).await;
        }
        let result = result?;
        if !result.ok {
            let text = result
                .error
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| tr!("mainStreaming.pair.notAccepted"));
            return Err(anyhow!(text));
        }
        if !self.moonlight.is_paired(address).await? {
            return Err(anyhow!(tr!("mainStreaming.pair.stillNotPaired")));
        }
        Ok(())
    }

    pub(super) fn pair_moonlight_later(self: &Arc<Self>, h: &StoredHost) {
        let (inner, h) = (self.clone(), h.clone());
        let id = h.id.clone();
        let mut st = self.state();
        let job = self.share_done(async move {
            let paired = async {
                inner.ensure_moonlight().await?;
                let (conn, address) = inner.reach(&h).await?;
                if !inner.moonlight.is_paired(&address).await? {
                    inner.pair_moonlight(&conn, &address, |_| {}).await?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let rt = inner.runtime(&h.id);
            match paired {
                Ok(()) => {
                    rt.lock().stream_error = None;
                    inner.log.info(format!("Moonlight paired with {}", h.name));
                }
                Err(err) => {
                    inner.log.warn(format!(
                        "Moonlight pairing with {} failed: {}",
                        h.name,
                        message(&err)
                    ));
                    rt.lock().stream_error = Some(moonlight_retry_text());
                }
            }
            inner.emit_status();
            inner.state().moonlight_pairs.remove(&h.id);
        });
        st.moonlight_pairs.insert(id, job);
    }

    pub(super) fn pair_error_text(&self, err: &anyhow::Error, address: &str) -> String {
        if let Some(e) = err.downcast_ref::<HostRequestError>() {
            return match e.code.as_str() {
                "wrong-pin" => tr!("mainStreaming.pair.wrongPin"),
                "expired" => tr!("mainStreaming.pair.expired"),
                "locked" => tr!("mainStreaming.pair.locked"),
                "not-pairing" => tr!("mainStreaming.pair.notShowing"),
                "is-host" => tr!("mainStreaming.pair.isHost"),
                _ => message(err),
            };
        }
        if err.downcast_ref::<CertificateMismatchError>().is_some() {
            return message(err);
        }
        self.log
            .warn(format!("pairing with {address} failed: {}", message(err)));
        tr!(
            "mainStreaming.pair.unreachable",
            "address" => address,
            "error" => friendly_net_error(err)
        )
    }

    // --- streams ------------------------------------------------------------------------------------------------------

    fn emit_session(&self, session: StreamSession) {
        if !self.state().disposed {
            self.deps
                .events
                .emit(PlayOutEvent::StreamingSession(session));
        }
    }

    fn set_session(&self, s: &ActiveStream, state: StreamSessionState, text: Option<String>) {
        let session = {
            let mut now = s.now.lock();
            now.session.state = state;
            now.session.message = text.filter(|text| !text.is_empty());
            now.session.clone()
        };
        self.emit_session(session);
    }

    fn stream_target(&self, game_id: &str, host_id: Option<&str>) -> anyhow::Result<StreamTarget> {
        let host_id = host_id.filter(|id| !id.is_empty());
        let remote = self.state().remote.clone();
        let list = remote.also_on_host.get(game_id);
        let mut list = list.into_iter().flatten();
        let listed = match host_id {
            Some(id) => list.find(|i| i.host_id == id),
            None => list.next(),
        };
        let pick = match listed {
            Some(i) => Some((i.host_id.clone(), i.host_game_id.clone())),
            None => parse_remote_game_id(game_id)
                .filter(|parsed| host_id.map_or(true, |id| id == parsed.host_id))
                .map(|parsed| (parsed.host_id, parsed.host_game_id)),
        };
        let (host_id, host_game_id) =
            pick.ok_or_else(|| anyhow!(tr!("mainStreaming.hosts.noneOffers")))?;
        let host = self
            .stored_host(&host_id)
            .ok_or_else(|| anyhow!(tr!("mainStreaming.stream.notPaired")))?;
        Ok(StreamTarget { host, host_game_id })
    }

    fn prepare_error_text(&self, err: &anyhow::Error, name: &str) -> String {
        if let Some(e) = err.downcast_ref::<HostRequestError>() {
            let own = Some(message(err)).filter(|text| !text.is_empty());
            return match e.code.as_str() {
                "busy" => own.unwrap_or_else(|| tr!("mainStreaming.stream.busy", "name" => name)),
                "not-installed" => {
                    own.unwrap_or_else(|| tr!("mainStreaming.stream.notInstalled", "name" => name))
                }
                "unauthorized" => tr!("mainStreaming.stream.unauthorized", "name" => name),
                _ => own.unwrap_or_default(),
            };
        }
        self.log.warn(format!(
            "preparing the stream on {name} failed: {}",
            message(err)
        ));
        tr!(
            "mainStreaming.stream.noAnswer",
            "name" => name,
            "error" => friendly_net_error(err)
        )
    }

    /// The stream `s` is over: another one may start.
    fn drop_stream(&self, s: &Arc<ActiveStream>) {
        let mut st = self.state();
        if st.stream.as_ref().is_some_and(|now| Arc::ptr_eq(now, s)) {
            st.stream = None;
        }
    }

    pub(super) async fn stream_game(
        self: &Arc<Self>,
        game_id: &str,
        host_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ready().await;
        let already = || Err(anyhow!(tr!("mainStreaming.stream.alreadyRunning")));
        if self.state().stream.is_some() {
            return already();
        }
        let StreamTarget {
            host: h,
            host_game_id,
        } = self.stream_target(game_id, host_id)?;
        let session = StreamSession {
            game_id: game_id.to_string(),
            host_id: h.id.clone(),
            host_name: h.name.clone(),
            state: StreamSessionState::Preparing,
            message: None,
        };
        let s = Arc::new(ActiveStream {
            host_game_id,
            now: Mutex::new(ActiveStreamNow {
                session: session.clone(),
                cancelled: false,
                conn: None,
                child: None,
                pair_child: None,
                minimized: false,
                timer: None,
                warning: None,
            }),
        });
        {
            let mut st = self.state();
            if st.stream.is_some() {
                drop(st);
                return already();
            }
            st.stream = Some(s.clone());
        }
        self.emit_session(session);
        let Err(err) = self.open_stream(&s, &h).await else {
            return Ok(());
        };
        self.drop_stream(&s);
        if err.downcast_ref::<Cancelled>().is_some() || s.cancelled() {
            self.set_session(&s, StreamSessionState::Ended, None);
            return Ok(());
        }
        let text = message(&err);
        self.log.warn(format!(
            "stream of {game_id} from {} failed: {text}",
            h.name
        ));
        self.set_session(&s, StreamSessionState::Error, Some(text));
        Err(err)
    }

    async fn open_stream(
        self: &Arc<Self>,
        s: &Arc<ActiveStream>,
        h: &StoredHost,
    ) -> anyhow::Result<()> {
        let check = || -> anyhow::Result<()> {
            if s.cancelled() || self.state().disposed {
                return Err(Cancelled.into());
            }
            Ok(())
        };
        let (conn, address) = self.reach(h).await?;
        s.now.lock().conn = Some(conn.clone());
        check()?;
        self.ensure_moonlight().await?;
        check()?;
        let pairing = self.state().moonlight_pairs.get(&h.id).cloned();
        if let Some(pairing) = pairing {
            pairing.await;
        }
        check()?;
        if !self.moonlight.is_paired(&address).await? {
            self.set_session(s, StreamSessionState::Pairing, None);
            let paired = self
                .pair_moonlight(&conn, &address, |child| {
                    let stopped = {
                        let mut now = s.now.lock();
                        now.pair_child = Some(child.clone());
                        now.cancelled
                    };
                    // Stopped while the pair window was opening: close it at once.
                    if stopped {
                        kill_running(child);
                    }
                })
                .await;
            let rt = self.runtime(&h.id);
            if let Err(err) = paired {
                check()?;
                rt.lock().stream_error = Some(moonlight_retry_text());
                self.emit_status();
                return Err(anyhow!(tr!(
                    "mainStreaming.pair.moonlightFailed",
                    "name" => &h.name,
                    "error" => message(&err)
                )));
            }
            rt.lock().stream_error = None;
            self.emit_status();
        }
        check()?;
        match conn.prepare_stream(&s.host_game_id).await {
            Ok(prepared) => s.now.lock().warning = prepared.warning,
            Err(err) => return Err(anyhow!(self.prepare_error_text(&err, &h.name))),
        }
        check()?;
        self.set_session(s, StreamSessionState::Connecting, None);
        let opts = self.settings().streaming;
        let screen = match opts.resolution {
            StreamResolution::Auto => (self.deps.screen_size)(),
            _ => None,
        };
        let child = self
            .moonlight
            .stream(
                &address,
                SUNSHINE_APP_NAME,
                &MoonlightStreamOptions {
                    resolution: opts.resolution,
                    screen: screen.map(|s| MoonlightScreen {
                        width: f64::from(s.width),
                        height: f64::from(s.height),
                    }),
                    fps: opts.fps,
                    bitrate_kbps: opts.bitrate_kbps,
                    display_mode: MoonlightDisplayMode::Fullscreen,
                },
            )
            .await?;
        s.now.lock().child = Some(child.clone());
        self.watch_stream(s, &child);
        // Stopped (or PlayOut quit) while Moonlight was starting.
        if s.cancelled() {
            child.kill();
        }
        Ok(())
    }

    fn watch_stream(self: &Arc<Self>, s: &Arc<ActiveStream>, child: &MoonlightChild) {
        let tail: Arc<Mutex<String>> = Arc::default();
        child.on_stderr({
            let tail = tail.clone();
            move |chunk: &[u8]| {
                let mut tail = tail.lock();
                tail.push_str(&String::from_utf8_lossy(chunk));
                keep_tail(&mut tail);
            }
        });
        // Like a local game: PlayOut steps out of the way while the stream window plays.
        if self.settings().ui.minimize_while_playing {
            self.deps.window.minimize();
            s.now.lock().minimized = true;
        }
        let timer = self.after(self.io.streaming_after_ms, {
            let (s, child) = (s.clone(), child.clone());
            move |inner| {
                let current = {
                    let st = inner.state();
                    st.stream.as_ref().is_some_and(|now| Arc::ptr_eq(now, &s))
                };
                if current && !child.has_exited() && !s.cancelled() {
                    inner.set_session(&s, StreamSessionState::Streaming, None);
                }
            }
        });
        s.now.lock().timer = timer;
        let (inner, s, child) = (self.clone(), s.clone(), child.clone());
        self.spawn(async move {
            let code = child.closed().await;
            inner.stream_closed(&s, &tail, code).await;
        });
    }

    async fn stream_closed(
        self: &Arc<Self>,
        s: &Arc<ActiveStream>,
        tail: &Mutex<String>,
        code: Option<i32>,
    ) {
        let (minimized, cancelled) = {
            let mut now = s.now.lock();
            set_timer(&mut now.timer, None);
            (now.minimized, now.cancelled)
        };
        // PlayOut takes the foreground back after a stream it did not end itself, also when it stayed open: the
        // controller only drives PlayOut while it is the active window. A window closed to the tray stays there.
        if minimized || (!cancelled && self.deps.window.is_visible()) {
            self.deps.window.restore();
        }
        self.drop_stream(s);
        self.refresh_after_stream();
        if cancelled {
            return self.set_session(s, StreamSessionState::Ended, None);
        }
        // The host may not have started the game: Moonlight only shows that as the stream closing.
        let host_error = self.host_launch_error(s).await;
        // A newer stream started meanwhile: its session replaced this one.
        if self.state().stream.is_some() {
            return;
        }
        let (state, warning) = {
            let now = s.now.lock();
            (now.session.state, now.warning.clone())
        };
        if let Some(error) = host_error.filter(|e| !e.is_empty()) {
            let text = tr!("mainStreaming.stream.hostCouldNotStart", "error" => error);
            self.set_session(s, StreamSessionState::Error, Some(text));
        } else if state == StreamSessionState::Streaming {
            self.set_session(s, StreamSessionState::Ended, None);
        } else {
            let mut text = moonlight_failure(&tail.lock(), code);
            if let Some(warning) = warning.filter(|w| !w.is_empty()) {
                text = format!("{text}. {warning}");
            }
            self.set_session(s, StreamSessionState::Error, Some(text));
        }
    }

    /// A stream of a host's game closed: the host played and timed it, so its offer is asked again soon after (as a game
    /// ending here sends its session), and the game's card moves to the front of Recent without waiting for the next
    /// refresh. Only while this PC syncs play time: nothing else of the offer changed.
    fn refresh_after_stream(self: &Arc<Self>) {
        if self.state().disposed || !self.settings().streaming.sync_playtime {
            return;
        }
        let timer = self.after(self.playtime_after_game_ms(), |inner| {
            inner.state().stream_end_timer = None;
            if !inner.asleep() {
                inner.refresh_remote(false);
            }
        });
        set_timer(&mut self.state().stream_end_timer, timer);
    }

    /// The host's recent launch failure for this stream's game, or None (also when the host does not answer).
    async fn host_launch_error(&self, s: &ActiveStream) -> Option<String> {
        let conn = s.now.lock().conn.clone()?;
        let status = with_timeout(conn.stream_status(), STREAM_STATUS_WAIT_MS, "stream status");
        match status.await {
            Ok(status) => status
                .last_error
                .filter(|e| e.game_id == s.host_game_id)
                .map(|e| e.message),
            Err(err) => {
                self.log.debug(format!("stream status: {}", message(&err)));
                None
            }
        }
    }

    pub(super) async fn stop_stream(&self) {
        let Some(s) = self.state().stream.clone() else {
            return;
        };
        let conn = {
            let mut now = s.now.lock();
            now.cancelled = true;
            now.conn.clone()
        };
        // Moonlight's pair window first: closing it ends the pairing step at once (it would otherwise wait for the
        // host).
        s.kill_pair_window();
        if let Some(conn) = conn {
            let stopped = with_timeout(conn.stop_stream(), 5_000, "stopping the stream").await;
            if let Err(err) = stopped {
                self.log.debug(format!("stop stream: {}", message(&err)));
            }
        }
        s.kill_window();
    }
}
