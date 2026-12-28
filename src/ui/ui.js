(() => {
  const LANG_KEY = "bitlumen_lang";
  const CLEAR_SECRET_FLAGS = ["clearPassword", "clearJackettKey", "clearProwlarrKey"];
  const STR = window.BitLumenStrings;
  const app = document.getElementById("app");
  let toastTimer = 0;
  let copyTimer = 0;
  let toastEl = null;

  const state = {
    lang: readSavedLang(),
    tab: "connect",
    query: "",
    copiedKey: "",
    toast: "",
    toastErr: false,
    dirty: false,
    netInfoOpen: false,
    portOpen: false,
    focusTarget: "",
    authChecked: false,
    passwordSet: false,
    signedIn: false,
    loginBusy: false,
    status: null,
    sources: null,
    devices: null,
    tasks: [],
    draft: {},
    editingSourceId: "",
    editSourceDraft: null,
    addSourceOpen: false,
    addSourceDraft: { name: "", kind: "torznab", url: "", apiKey: "" },
    savingSources: false,
  };

  function readSavedLang() {
    try {
      const saved = window.localStorage.getItem(LANG_KEY);
      if (saved === "ru" || saved === "en") return saved;
    } catch (_err) {
      // Storage may be disabled in sandboxed WebViews.
    }
    return (navigator.language || "en").toLowerCase().indexOf("ru") === 0 ? "ru" : "en";
  }

  function t(key) {
    const dict = state.lang === "ru" ? STR.RU : STR.EN;
    return dict[key] !== undefined ? dict[key] : key;
  }

  function el(tag, cls, text) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined) n.textContent = text;
    return n;
  }

  function syncToast() {
    if (!state.toast) {
      if (toastEl) {
        toastEl.remove();
        toastEl = null;
      }
      return;
    }
    if (!toastEl) toastEl = el("div");
    toastEl.className = `toast${state.toastErr ? " is-err" : ""}`;
    toastEl.setAttribute("role", "status");
    toastEl.textContent = "";
    toastEl.appendChild(el("span", "dot"));
    toastEl.appendChild(el("span", "", state.toast));
    if (!toastEl.parentNode) document.body.appendChild(toastEl);
  }

  function showToast(msg, isErr) {
    state.toast = msg;
    state.toastErr = Boolean(isErr);
    window.clearTimeout(toastTimer);
    syncToast();
    toastTimer = window.setTimeout(() => {
      state.toast = "";
      syncToast();
    }, 3200);
  }

  function checkUnauthorized(res, url) {
    if (res.status === 401 && url !== "/api/local/login") {
      state.signedIn = false;
      state.passwordSet = true;
      if (window.BitLumenAuth) window.BitLumenAuth.closeEvents();
      render();
      throw new Error(t("loginInvalid"));
    }
  }

  function parseJsonBody(res) {
    return res.json().catch(() => {
      // Non-JSON error bodies fall back to HTTP status.
      return {};
    });
  }

  function reqJson(url, opts) {
    return fetch(url, opts).then((res) => {
      checkUnauthorized(res, url);
      return parseJsonBody(res).then((body) => {
        if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
        return body;
      });
    });
  }

  function deleteReq(url) {
    return fetch(url, { method: "DELETE" }).then((res) => {
      checkUnauthorized(res, url);
      if (res.status === 204 || res.ok) return {};
      return parseJsonBody(res).then((body) => {
        throw new Error(body.error || `HTTP ${res.status}`);
      });
    });
  }

  function postJson(url, payload) {
    return reqJson(url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
  }

  function refreshAll() {
    return Promise.all([
      reqJson("/api/local/status"),
      reqJson("/api/local/sources"),
      reqJson("/api/local/devices").catch(() => {
        // Devices API is optional while pairing table initializes.
        return { pending: [], devices: [] };
      }),
      reqJson("/api/local/tasks").catch(() => {
        // Active tasks list falls back to empty while server initializes.
        return { tasks: [] };
      }),
    ]).then(([status, sources, devices, tasksRes]) => {
      state.status = status;
      state.sources = sources;
      state.devices = devices;
      state.tasks = Array.isArray(tasksRes.tasks) ? tasksRes.tasks : [];
      state.passwordSet = Boolean(status && status.hasPassword);
      if (!state.dirty && window.BitLumenServer) window.BitLumenServer.syncDraft(state, status);
      render();
    });
  }

  function saveConfig(patch) {
    return postJson("/api/local/config", patch)
      .then((res) => {
        state.dirty = false;
        showToast(res.restartRequired ? t("savedRestart") : t("saved"));
        return refreshAll();
      })
      .catch((err) => {
        // Report validation or save error via toast.
        showToast(String(err.message || err), true);
      });
  }

  function saveSources(patch) {
    if (state.savingSources) return Promise.resolve(false);
    state.savingSources = true;
    render();
    return postJson("/api/local/sources", patch)
      .then((res) => {
        state.savingSources = false;
        state.sources = res;
        render();
        showToast(t("saved"));
        return true;
      })
      .catch((err) => {
        // Surface invalid source URL or server error via toast.
        state.savingSources = false;
        render();
        showToast(String(err.message || err), true);
        return false;
      });
  }

  function confirmAction(btn, idleText, iconName, onOk) {
    let armed = false;
    let timer = 0;
    btn.addEventListener("click", () => {
      if (!armed) {
        armed = true;
        btn.classList.add("confirming");
        btn.textContent = t("confirm");
        timer = window.setTimeout(() => {
          armed = false;
          btn.classList.remove("confirming");
          btn.textContent = "";
          if (iconName) btn.appendChild(STR.iconSvg(iconName, 15));
          else btn.textContent = idleText;
        }, 3200);
        return;
      }
      window.clearTimeout(timer);
      onOk();
    });
    return btn;
  }

  function confirmGhostBtn(label, onOk) {
    const btn = el("button", "btn ghost-danger sm", label);
    btn.type = "button";
    return confirmAction(btn, label, "", onOk);
  }

  function confirmTrashBtn(label, onOk) {
    const btn = el("button", "btn icon-btn ghost-danger sm");
    btn.type = "button";
    btn.title = label;
    btn.setAttribute("aria-label", label);
    btn.appendChild(STR.iconSvg("trash", 15));
    return confirmAction(btn, "", "trash", onOk);
  }

  function openConfirmDialog(opts) {
    const old = document.getElementById("bl-confirm-dialog");
    if (old) old.remove();
    const dlg = el("dialog", "bl-dialog");
    dlg.id = "bl-confirm-dialog";
    const body = el("div", "dialog-body");
    body.appendChild(el("h3", "dialog-title", opts.title));
    body.appendChild(el("p", "dialog-text", opts.text));
    dlg.appendChild(body);
    const foot = el("div", "dialog-foot");
    const cBtn = el("button", "btn ghost sm", t("cancel"));
    cBtn.type = "button";
    cBtn.addEventListener("click", () => dlg.close());
    const oBtn = el("button", "btn danger sm", opts.confirmLabel);
    oBtn.type = "button";
    oBtn.addEventListener("click", () => { dlg.close(); opts.onConfirm(); });
    foot.appendChild(cBtn);
    foot.appendChild(oBtn);
    dlg.appendChild(foot);
    document.body.appendChild(dlg);
    if (typeof dlg.showModal === "function") dlg.showModal();
  }

  function triggerCopy(key, val) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(val).catch(() => {
        // Ignore clipboard API denial on non-HTTPS LAN origins.
      });
    }
    state.copiedKey = key;
    window.clearTimeout(copyTimer);
    render();
    copyTimer = window.setTimeout(() => {
      if (state.copiedKey === key) { state.copiedKey = ""; render(); }
    }, 1600);
  }

  function makeCtx() {
    return {
      state, t, el, iconSvg: STR.iconSvg, render, showToast, refreshAll, postJson, deleteReq,
      saveConfig, saveSources, triggerCopy, confirmGhostBtn, confirmTrashBtn, openConfirmDialog,
      clearOwnerPassword: () => saveConfig({ [CLEAR_SECRET_FLAGS[0]]: true }),
      openNetworkSettings: () => { state.tab = "server"; state.focusTarget = "sec-network"; render(); },
    };
  }

  function renderHeader(ctx, shell, showControls) {
    const status = state.status || {};
    const bar = el("header", "topbar");
    const mark = el("div", "brand-mark");
    const badge = el("span", "brand-badge");
    badge.appendChild(STR.brandSvg(16));
    mark.appendChild(badge);
    mark.appendChild(el("span", "", "bitlumen"));
    mark.appendChild(el("span", "ver-tag tnum", String(status.version || "0.2.0").replace(/^bitlumen\s+/i, "")));
    bar.appendChild(mark);

    if (showControls) {
      const pill = el("div", "status-pill tnum");
      const mode = (status.network && status.network.mode) || "coordinator";
      pill.appendChild(el("span", `dot${mode === "ip" || !status.tls ? " warn" : ""}`));
      pill.appendChild(el("span", "", t("statusPill")(Boolean(status.tls), status.activeTasks || state.tasks.length || 0, status.effectiveBudgetMb || 32, mode)));
      bar.appendChild(pill);
    } else {
      bar.appendChild(el("div"));
    }

    const right = el("div", "topbar-right");
    const lang = el("div", "lang-switch");
    ["ru", "en"].forEach((code) => {
      const b = el("button", `lang-btn${state.lang === code ? " active" : ""}`, code.toUpperCase());
      b.type = "button";
      b.addEventListener("click", () => {
        state.lang = code;
        try { window.localStorage.setItem(LANG_KEY, code); } catch (_e) { /* Private mode storage ignored. */ }
        render();
      });
      lang.appendChild(b);
    });
    right.appendChild(lang);
    if (showControls && state.passwordSet && state.signedIn && window.BitLumenAuth) {
      const outBtn = el("button", "btn ghost sm", t("logoutBtn"));
      outBtn.type = "button";
      outBtn.addEventListener("click", () => {
        window.BitLumenAuth.logout(ctx);
      });
      right.appendChild(outBtn);
    }
    bar.appendChild(right);
    shell.appendChild(bar);
  }

  function renderTabs(shell) {
    const status = state.status || {};
    const nav = el("nav", "tabs");
    nav.setAttribute("role", "tablist");
    const devCount = state.devices && state.devices.devices ? state.devices.devices.length : 0;
    const searchOn = state.sources && (state.sources.sources || []).some((s) => !(state.sources.disabledSourceIds || []).includes(s.id) && s.enabled !== false);
    const items = [
      { id: "connect", label: t("tabConnect"), count: devCount },
      { id: "releases", label: t("tabTasks"), count: state.tasks.length },
      { id: "search", label: t("tabSearch"), dot: searchOn ? "ok" : "warn" },
      { id: "server", label: t("tabServer"), dot: state.dirty || (status.network && status.network.restartRequired) ? "warn" : "" },
    ];
    for (let i = 0; i < items.length; i++) {
      const it = items[i];
      const b = el("button", `tab${state.tab === it.id ? " active" : ""}`);
      b.type = "button";
      b.setAttribute("role", "tab");
      if (it.dot) b.appendChild(el("span", `dot${it.dot === "warn" ? " warn" : ""}`));
      b.appendChild(el("span", "", it.label));
      if (it.count !== undefined) b.appendChild(el("span", "tab-count tnum", String(it.count)));
      b.addEventListener("click", () => { state.tab = it.id; render(); });
      nav.appendChild(b);
    }
    shell.appendChild(nav);
  }

  function render() {
    document.documentElement.lang = state.lang;
    document.title = t("pageTitle");
    app.textContent = "";
    const ctx = makeCtx();
    const shell = el("main", `shell${state.signedIn && state.tab === "releases" ? " is-releases-view" : ""}`);
    if (!state.authChecked) {
      renderHeader(ctx, shell, false);
      app.appendChild(shell);
      return;
    }
    if (state.passwordSet && !state.signedIn && window.BitLumenAuth) {
      renderHeader(ctx, shell, false);
      window.BitLumenAuth.renderLogin(ctx, shell);
      app.appendChild(shell);
      return;
    }
    renderHeader(ctx, shell, true);
    if (window.BitLumenDevices) window.BitLumenDevices.renderSpotlight(ctx, shell);
    renderTabs(shell);
    const panel = el("div", "tabpanel");
    if (state.tab === "connect" && window.BitLumenViews) window.BitLumenViews.renderConnectTab(ctx, panel);
    else if (state.tab === "releases" && window.BitLumenReleases) window.BitLumenReleases.renderReleasesTab(ctx, panel);
    else if (state.tab === "search" && window.BitLumenViews) window.BitLumenViews.renderSearchTab(ctx, panel);
    else if (window.BitLumenServer) window.BitLumenServer.renderServerTab(ctx, panel);
    shell.appendChild(panel);
    app.appendChild(shell);
    if (state.focusTarget) {
      const node = document.getElementById(state.focusTarget);
      state.focusTarget = "";
      if (node && typeof node.scrollIntoView === "function") node.scrollIntoView({ behavior: "smooth", block: "start" });
    }
  }

  window.addEventListener("beforeunload", () => {
    if (window.BitLumenAuth) window.BitLumenAuth.closeEvents();
  });
  window.addEventListener("keydown", (ev) => {
    if (ev.key === "/" && state.signedIn && state.tab === "releases") {
      const active = document.activeElement;
      if (!active || (active.tagName !== "INPUT" && active.tagName !== "TEXTAREA")) {
        const inp = document.querySelector(".search-input");
        if (inp) { ev.preventDefault(); inp.focus(); }
      }
    }
  });

  function boot() {
    reqJson("/api/local/state")
      .then((res) => {
        state.authChecked = true;
        state.passwordSet = Boolean(res.passwordSet);
        state.signedIn = Boolean(res.signedIn);
        if (state.signedIn) {
          if (window.BitLumenAuth) window.BitLumenAuth.connectEvents(makeCtx());
          return refreshAll();
        }
        render();
        return undefined;
      })
      .catch((err) => {
        // Show startup fetch error if server API is unreachable.
        showToast(String(err.message || err), true);
      });
  }

  render();
  boot();
})();
