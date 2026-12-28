(() => {
  let eventSource = null;

  function closeEvents() {
    if (eventSource) {
      eventSource.close();
      eventSource = null;
    }
  }

  function connectEvents(ctx) {
    closeEvents();
    if (!ctx.state.signedIn || typeof window.EventSource !== "function") return;
    const es = new window.EventSource("/api/local/events");
    es.addEventListener("update", () => {
      ctx.refreshAll().catch(() => {
        // Retry on next SSE event or user action.
      });
    });
    eventSource = es;
  }

  function storeBrowserCredential(form) {
    if (
      typeof window.PasswordCredential !== "function" ||
      !navigator.credentials ||
      typeof navigator.credentials.store !== "function"
    ) {
      return;
    }
    try {
      const cred = new window.PasswordCredential(form);
      navigator.credentials.store(cred).catch(() => {
        // Credential storage is optional and may be denied by the browser.
      });
    } catch (_err) {
      // Ignore unsupported PasswordCredential constructor options.
    }
  }

  function logout(ctx) {
    const done = () => {
      closeEvents();
      ctx.state.signedIn = false;
      ctx.state.status = null;
      ctx.state.tasks = [];
      ctx.state.devices = null;
      ctx.state.sources = null;
      ctx.showToast(ctx.t("loggedOut"));
      ctx.render();
    };
    return ctx.postJson("/api/local/logout", {}).then(done, () => {
      // Clear local UI state even if session already expired.
      done();
    });
  }

  function renderLogin(ctx, shell) {
    const card = ctx.el("section", "surface surface-block login-card");
    card.appendChild(ctx.el("h1", "login-title", ctx.t("loginTitle")));
    card.appendChild(ctx.el("p", "login-sub", ctx.t("loginSub")));
    const form = ctx.el("form", "login-form");
    form.method = "post";
    form.action = "/api/local/login";

    const userIn = ctx.el("input", "sr-only");
    userIn.type = "text";
    userIn.name = "username";
    userIn.autocomplete = "username";
    userIn.value = "owner";
    userIn.readOnly = true;
    userIn.tabIndex = -1;
    userIn.setAttribute("aria-hidden", "true");

    const inp = ctx.el("input", "ctrl");
    inp.id = "login-password";
    inp.name = "password";
    inp.type = "password";
    inp.autocomplete = "current-password";
    inp.required = true;
    inp.placeholder = ctx.t("loginPassPh");

    const btn = ctx.el("button", "btn primary login-submit", ctx.t("loginBtn"));
    btn.type = "submit";
    btn.disabled = ctx.state.loginBusy;

    form.appendChild(userIn);
    form.appendChild(inp);
    form.appendChild(btn);
    form.addEventListener("submit", (ev) => {
      ev.preventDefault();
      if (ctx.state.loginBusy) return;
      const password = inp.value;
      ctx.state.loginBusy = true;
      btn.disabled = true;
      ctx
        .postJson("/api/local/login", { password })
        .then(() => {
          storeBrowserCredential(form);
          ctx.state.loginBusy = false;
          inp.value = "";
          ctx.state.signedIn = true;
          connectEvents(ctx);
          return ctx.refreshAll();
        })
        .catch((err) => {
          ctx.state.loginBusy = false;
          btn.disabled = false;
          const msg = String(err.message || err);
          if (msg === "invalid_password") ctx.showToast(ctx.t("loginInvalid"), true);
          else if (msg === "too_many_requests") ctx.showToast(ctx.t("loginRateLimited"), true);
          else ctx.showToast(msg, true);
        });
    });
    card.appendChild(form);
    shell.appendChild(card);
    window.requestAnimationFrame(() => inp.focus());
  }

  window.BitLumenAuth = { closeEvents, connectEvents, logout, renderLogin, storeBrowserCredential };
})();
