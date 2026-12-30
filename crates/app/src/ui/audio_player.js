// `<usine-audio src>`: the inline player for audio embeds. Installed in the
// document head after MEDIA_FALLBACK (see AUDIO_PLAYER in media.rs).
//
// It holds no `<audio>` until Play is pressed, and at most one player on the
// page has one. On WebKitGTK every loaded `<audio>` keeps an audio stream, and
// one that hangs blocks the others. `preload="none"` doesn't help: a refused
// protocol fails at once, and MEDIA_FALLBACK would then fetch the whole file.
// The exception is one let go while still opening: `usineReleaseMedia` (see
// MEDIA_FALLBACK) keeps it, silent, until it can be torn down safely.
//
// It fires bubbling `play` and `pause` events of its own, which the app can
// listen for on any element around it; those of an `<audio>` don't bubble.
(() => {
  const svg = (body) =>
    `<svg viewBox="0 0 16 16" width="14" height="14" fill="currentColor" aria-hidden="true">${body}</svg>`;
  const speaker = '<path d="M2 6v4h2.5L8 13V3L4.5 6z"/>';
  const stroke = 'fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"';
  const ICONS = {
    play: svg('<path d="M4 2.5v11l9-5.5z"/>'),
    pause: svg('<path d="M4 3h3v10H4zM9 3h3v10H9z"/>'),
    sound: svg(`${speaker}<path ${stroke} d="M10.2 5.8a3 3 0 0 1 0 4.4M12 4a5.6 5.6 0 0 1 0 8"/>`),
    muted: svg(`${speaker}<path ${stroke} d="M10.5 6l4 4M14.5 6l-4 4"/>`),
  };

  // Shared by every inline player until the app restarts.
  const sound = { volume: 1, muted: false };
  const players = new Set();
  // The player holding the page's one inline `<audio>`.
  let current = null;
  // How long a local sound may take to open. Past that, the audio output is stuck.
  const PATIENCE_MS = 8000;
  // By `src`, where a clip whose player left the page was: its next player
  // resumes there.
  const left = new Map();

  const clock = (seconds) => {
    const s = Math.floor(seconds);
    const pad = (n) => String(n).padStart(2, "0");
    const [h, m] = [Math.floor(s / 3600), Math.floor(s / 60) % 60];
    return h ? `${h}:${pad(m)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
  };

  const make = (tag, className, props) =>
    Object.assign(document.createElement(tag), { className }, props);
  const slider = (className, label) => {
    const input = make("input", className, { type: "range", min: 0, max: 1, step: "any" });
    input.setAttribute("aria-label", label);
    return input;
  };
  const setIcon = (button, icon, label) => {
    if (button.dataset.icon === icon) return;
    button.dataset.icon = icon;
    button.innerHTML = ICONS[icon];
    button.title = label;
    button.setAttribute("aria-label", label);
  };

  class UsineAudio extends HTMLElement {
    static observedAttributes = ["src"];

    audio = null;
    // Whether it is playing, or will once loaded.
    wanted = false;
    // The audio has data, so its stream is open and it can be played, paused and
    // sought. WebKitGTK can report the metadata before that, when any of these
    // would block the page.
    loaded = false;
    // Kept here, not read from the audio, to outlive it.
    position = 0;
    duration = NaN;
    // Where the seek slider is being dragged to.
    drag = null;
    error = null;
    // The conversation it is in, and since when.
    chat = null;
    since = 0;
    // What the last `play` or `pause` event said.
    announced = false;

    // Not in the constructor: `createElement` forbids adding children there.
    connectedCallback() {
      players.add(this);
      if (!this.toggle) this.build();
      if (this.audio) this.append(this.audio);
      else if (!this.position) {
        const src = this.getAttribute("src");
        Object.assign(this, left.get(src));
        left.delete(src);
      }
      this.chat = this.closest(".session-turns");
      this.since = performance.now();
      this.render();
    }

    disconnectedCallback() {
      // A removed `<audio>` plays on only if it is back in the page by the end
      // of the task. It waits here for this node, if that is only being moved,
      // or for its heir.
      if (this.audio) document.body.append(this.audio);
      setTimeout(() => {
        if (this.isConnected) return;
        players.delete(this);
        const heir = this.heir();
        const { position, duration } = this;
        if (heir) heir.takeOver(this);
        else if (position) left.set(this.getAttribute("src"), { position, duration });
        this.release();
      });
    }

    // The player that just replaced this one in the conversation: a clip in the
    // agent's live work moves to its reply once that is in.
    heir() {
      if (!this.chat?.isConnected) return undefined;
      const src = this.getAttribute("src");
      return [...players].findLast(
        (p) =>
          p.chat === this.chat &&
          p.getAttribute("src") === src &&
          !p.audio &&
          !p.position &&
          performance.now() - p.since < 1000,
      );
    }

    takeOver(from) {
      this.position = from.position;
      this.duration = from.duration;
      if (from.audio) {
        this.audio = from.audio;
        this.wanted = from.wanted;
        this.loaded = from.loaded;
        from.audio = null;
        current = this;
        this.append(this.audio);
      }
      this.render();
    }

    attributeChangedCallback(_name, before, after) {
      if (before === after) return;
      this.release();
      this.position = 0;
      this.duration = NaN;
      this.drag = this.error = null;
      this.render();
    }

    build() {
      this.toggle = make("button", "ua-button", { type: "button" });
      this.toggle.onclick = () => (this.wanted ? this.pause() : this.play());
      this.time = make("span", "ua-time");
      this.seek = slider("ua-seek", "Seek");
      this.seek.oninput = () => {
        this.drag = Number(this.seek.value);
        this.render();
      };
      this.seek.onchange = () => this.commitSeek();
      // A drag that ends where it began fires no `change`.
      this.seek.onpointerdown = () => {
        const done = () => {
          removeEventListener("pointerup", done, true);
          removeEventListener("pointercancel", done, true);
          setTimeout(() => this.commitSeek());
        };
        addEventListener("pointerup", done, true);
        addEventListener("pointercancel", done, true);
      };
      this.message = make("span", "ua-error");
      this.message.setAttribute("role", "status");
      this.mute = make("button", "ua-button", { type: "button" });
      this.mute.onclick = () => {
        const silent = sound.muted || sound.volume === 0;
        setSound({ muted: !silent, volume: sound.volume || 1 });
      };
      this.volume = slider("ua-volume", "Volume");
      this.volume.oninput = () => setSound({ muted: false, volume: Number(this.volume.value) });
      this.append(this.toggle, this.time, this.seek, this.message, this.mute, this.volume);
    }

    play() {
      this.error = null;
      this.wanted = true;
      if (!this.audio) this.load();
      else if (this.loaded) this.audio.play().catch(() => {});
      this.render();
    }

    pause() {
      this.wanted = false;
      if (this.loaded) this.audio.pause();
      this.render();
    }

    load() {
      current?.release();
      current = this;
      const audio = (this.audio = make("audio", "", { hidden: true, preload: "auto" }));
      audio.volume = sound.volume;
      audio.muted = sound.muted;
      // Its events go to the player holding it, which may not be this one by
      // then (see `takeOver`).
      const on = (type, handler) =>
        audio.addEventListener(type, () => {
          const player = current;
          if (player?.audio !== audio) return;
          handler(player);
          player.render();
        });
      const setDuration = (player) => {
        if (audio.duration > 0) player.duration = audio.duration;
      };
      on("loadeddata", (player) => {
        player.loaded = true;
        setDuration(player);
        if (player.position) audio.currentTime = player.position;
        if (player.wanted) audio.play().catch(() => {});
      });
      // Local files only, once MEDIA_FALLBACK has swapped the source: a slow
      // download looks just like a stuck output.
      on("loadstart", () => {
        if (!audio.src.startsWith("data:")) return;
        setTimeout(() => {
          const player = current;
          if (player?.audio !== audio || player.loaded) return;
          if (player.wanted) player.error = "The audio output isn't responding";
          player.release();
        }, PATIENCE_MS);
      });
      on("durationchange", setDuration);
      on("timeupdate", (player) => {
        if (player.loaded) player.position = audio.currentTime;
      });
      // Something else can pause it too, such as the desktop's media keys.
      const follow = (player) => {
        if (player.loaded) player.wanted = !audio.paused;
      };
      on("play", follow);
      on("pause", follow);
      on("playing", () => {});
      on("waiting", () => {});
      on("ended", (player) => {
        player.wanted = false;
        audio.pause();
        audio.currentTime = player.position = 0;
      });
      on("error", (player) => {
        const src = audio.dataset.src;
        const reasons = window.usineMediaErrors || {};
        const why = reasons[src] || reasons[src.split("#")[0]];
        player.error = why ? `Can't play: ${why}` : "Can't play this audio";
        player.release();
      });
      // Attached, or MEDIA_FALLBACK wouldn't swap a local file's source. No
      // `autoplay`: "loadeddata" starts it, so one let go before that stays silent.
      audio.dataset.src = this.getAttribute("src") || "";
      audio.src = audio.dataset.src;
      this.append(audio);
    }

    // Give up the `<audio>` and its stream; the next Play resumes from here.
    release() {
      const { audio } = this;
      if (current === this) current = null;
      this.audio = null;
      this.wanted = this.loaded = false;
      if (!audio) return;
      window.usineReleaseMedia(audio);
      this.render();
    }

    commitSeek() {
      if (this.drag === null) return;
      this.position = this.drag;
      this.drag = null;
      if (this.loaded) this.audio.currentTime = this.position;
      this.render();
    }

    // Not at once: this can run while the app is updating the page.
    announce() {
      setTimeout(() => {
        if (!this.isConnected || this.announced === this.wanted) return;
        this.announced = this.wanted;
        this.dispatchEvent(new Event(this.wanted ? "play" : "pause", { bubbles: true }));
      });
    }

    render() {
      if (!this.toggle) return;
      if (this.announced !== this.wanted) this.announce();
      setIcon(this.toggle, this.wanted ? "pause" : "play", this.wanted ? "Pause" : "Play");

      const at = this.drag ?? this.position;
      const known = Number.isFinite(this.duration);
      const loading = this.wanted && !this.loaded;
      this.time.textContent = loading
        ? "Loading…"
        : known
          ? `${clock(at)} / ${clock(this.duration)}`
          : clock(at);
      this.seek.disabled = !known;
      this.seek.max = known ? this.duration : 1;
      this.seek.value = known ? at : 0;
      this.seek.setAttribute("aria-valuetext", clock(at));

      this.classList.toggle("failed", !!this.error);
      this.message.textContent = this.message.title = this.error || "";

      const silent = sound.muted || sound.volume === 0;
      setIcon(this.mute, silent ? "muted" : "sound", silent ? "Unmute" : "Mute");
      this.volume.value = sound.muted ? 0 : sound.volume;
    }
  }

  const setSound = (change) => {
    Object.assign(sound, change);
    if (current) {
      current.audio.volume = sound.volume;
      current.audio.muted = sound.muted;
    }
    for (const player of players) player.render();
  };

  // Anything else that makes sound (the lightbox) takes over. `loadstart` and
  // not just `play`: it may never get to play while we hold a stream. Video
  // thumbnails load muted.
  const yieldTo = ({ target }) => {
    if (!current || !(target instanceof HTMLMediaElement) || target === current.audio) return;
    // Let go while opening, so it won't play.
    if ("parked" in target.dataset) return;
    if (target.muted || target.defaultMuted) return;
    current.release();
  };
  document.addEventListener("loadstart", yieldTo, true);
  document.addEventListener("play", yieldTo, true);

  customElements.define("usine-audio", UsineAudio);
})();
