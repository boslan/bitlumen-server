(() => {
  function badgeMeta(ctx) {
    const net = (ctx.state.status && ctx.state.status.network) || {};
    if (net.mode === "custom") return { cls: "pill-link ok", label: ctx.t("badgeCustomHttps"), note: ctx.t("trustCustomHttps") };
    if (net.mode === "ip" || !(ctx.state.status && ctx.state.status.tls)) {
      return { cls: "pill-link warn", label: ctx.t("badgeIp"), note: ctx.t("trustIp") };
    }
    const isDefault = (net.coordinatorUrl || "").indexOf("acme.bitlumen.org") >= 0;
    return {
      cls: isDefault ? "pill-link ok" : "pill-link primary",
      label: isDefault ? ctx.t("badgeCoord") : ctx.t("badgeCustomCoord"),
      note: isDefault ? ctx.t("trustCoord") : ctx.t("trustCustomCoord"),
    };
  }

  function makeCopyBtn(ctx, key, val, primary) {
    const copied = ctx.state.copiedKey === key;
    const btn = ctx.el("button", copied ? "btn sm ok-flash" : primary ? "btn primary sm" : "btn sm");
    btn.type = "button";
    btn.appendChild(ctx.iconSvg(copied ? "check" : "copy", 14));
    btn.appendChild(ctx.el("span", "", copied ? ctx.t("copiedInline") : ctx.t("copy")));
    btn.addEventListener("click", () => ctx.triggerCopy(key, val));
    return btn;
  }

  function renderConnectTab(ctx, panel) {
    const status = ctx.state.status || {};
    const urls = status.urls && status.urls.length ? status.urls : [window.location.origin];
    const primaryBase = urls[0];
    const sAddr = ctx.el("section", "section");
    const hAddr = ctx.el("div", "sec-head");
    hAddr.appendChild(ctx.el("span", "sec-label", ctx.t("secAddress")));
    hAddr.appendChild(ctx.el("span", "sec-hint", ctx.t("secAddressHint")));
    sAddr.appendChild(hAddr);

    const surf = ctx.el("div", "surface");
    const block = ctx.el("div", "surface-block");
    const top = ctx.el("div", "addr-top");
    const badge = badgeMeta(ctx);
    const pill = ctx.el("button", badge.cls, badge.label);
    pill.type = "button";
    pill.addEventListener("click", ctx.openNetworkSettings);
    top.appendChild(pill);
    block.appendChild(top);

    const bar = ctx.el("div", "url-bar");
    const wrap = ctx.el("div", "url-text");
    const isHttps = primaryBase.indexOf("https://") === 0;
    const lock = ctx.el("span", `url-lock${isHttps ? "" : " is-http"}`);
    lock.appendChild(ctx.iconSvg(isHttps ? "lock" : "globe", 14));
    wrap.appendChild(lock);
    wrap.appendChild(ctx.el("code", "", primaryBase));
    bar.appendChild(wrap);
    bar.appendChild(makeCopyBtn(ctx, "primary", primaryBase, true));
    block.appendChild(bar);
    block.appendChild(ctx.el("p", "addr-caption", ctx.t("captionBase")));

    const trust = ctx.el("div", "trust-line");
    trust.appendChild(ctx.el("span", "", badge.note));
    const link = ctx.el("button", "inline-link", ctx.t("configureLink"));
    link.type = "button";
    link.addEventListener("click", ctx.openNetworkSettings);
    trust.appendChild(link);
    block.appendChild(trust);
    surf.appendChild(block);

    const alts = urls.slice(1);
    if (alts.length) {
      const det = ctx.el("details", "disclosure");
      det.appendChild(ctx.el("summary", "", ctx.t("otherUrls")(alts.length)));
      const db = ctx.el("div", "disclosure-body");
      for (let i = 0; i < alts.length; i++) {
        const u = alts[i];
        const r = ctx.el("div", "surface-row");
        const lead = ctx.el("div", "row-leading");
        const ico = ctx.el("span", "row-icon");
        ico.appendChild(ctx.iconSvg("globe", 15));
        const rm = ctx.el("div", "row-main");
        rm.appendChild(ctx.el("div", "row-sub", u));
        lead.appendChild(ico);
        lead.appendChild(rm);
        r.appendChild(lead);
        r.appendChild(makeCopyBtn(ctx, `alt-${i}`, u, false));
        db.appendChild(r);
      }
      db.appendChild(ctx.el("div", "disclosure-note", ctx.t("otherUrlsNote")));
      det.appendChild(db);
      surf.appendChild(det);
    }
    sAddr.appendChild(surf);
    panel.appendChild(sAddr);
    if (window.BitLumenDevices) window.BitLumenDevices.renderDevicesSection(ctx, panel);
  }

  function makeKindSelect(ctx, value, onChange) {
    const sel = ctx.el("select", "ctrl");
    const opts = ["torznab", "jackett", "prowlarr", "auto"];
    if (value && opts.indexOf(value) === -1) opts.push(value);
    opts.forEach((k) => {
      const opt = ctx.el("option", "", k);
      opt.value = k;
      sel.appendChild(opt);
    });
    sel.value = value || "torznab";
    sel.addEventListener("change", () => onChange(sel.value));
    return sel;
  }

  function makeLabeledField(ctx, labelText, ctrl) {
    const f = ctx.el("label", "field");
    f.appendChild(ctx.el("span", "field-label", labelText));
    f.appendChild(ctrl);
    return f;
  }

  function renderSourceEditForm(ctx, surf) {
    const draft = ctx.state.editSourceDraft;
    if (!draft) return;
    const form = ctx.el("form", "source-edit-form");
    const grid = ctx.el("div", "fields");

    const nameIn = ctx.el("input", "ctrl");
    nameIn.placeholder = ctx.t("srcNamePh");
    nameIn.value = draft.name;
    nameIn.addEventListener("input", () => { draft.name = nameIn.value; });

    const kindSel = makeKindSelect(ctx, draft.kind, (v) => { draft.kind = v; });

    const urlIn = ctx.el("input", "ctrl");
    urlIn.type = "text";
    urlIn.inputMode = "url";
    urlIn.autocomplete = "off";
    urlIn.spellcheck = false;
    urlIn.required = true;
    urlIn.placeholder = ctx.t("srcUrlPh");
    urlIn.value = draft.url;
    urlIn.addEventListener("input", () => { draft.url = urlIn.value; });

    const keyField = ctx.el("div", "field");
    const keyLbl = ctx.el("span", "field-label");
    keyLbl.appendChild(ctx.el("span", "", ctx.t("srcKeyLabel")));
    const badgeCls = draft.clearApiKey ? "pill warn" : draft.hasKey ? "pill ok" : "pill";
    const badgeTxt = draft.clearApiKey ? ctx.t("stateWillClear") : draft.hasKey ? ctx.t("stateSet") : ctx.t("stateUnset");
    const badgeEl = ctx.el("span", badgeCls, badgeTxt);
    keyLbl.appendChild(badgeEl);
    keyField.appendChild(keyLbl);

    const keyRow = ctx.el("div", "input-row");
    const keyIn = ctx.el("input", "ctrl");
    keyIn.type = "password";
    keyIn.autocomplete = "off";
    keyIn.spellcheck = false;
    keyIn.setAttribute("data-1p-ignore", "true");
    keyIn.setAttribute("data-lpignore", "true");
    keyIn.placeholder = draft.hasKey && !draft.clearApiKey ? ctx.t("keepEmpty") : ctx.t("srcKeyPh");
    keyIn.value = draft.apiKey;
    let clrBtn = null;
    const syncKeyState = () => {
      badgeEl.className = draft.clearApiKey ? "pill warn" : draft.hasKey ? "pill ok" : "pill";
      badgeEl.textContent = draft.clearApiKey ? ctx.t("stateWillClear") : draft.hasKey ? ctx.t("stateSet") : ctx.t("stateUnset");
      keyIn.placeholder = draft.hasKey && !draft.clearApiKey ? ctx.t("keepEmpty") : ctx.t("srcKeyPh");
      if (clrBtn) clrBtn.textContent = draft.clearApiKey ? ctx.t("undoClear") : ctx.t("clearBtn");
    };
    keyIn.addEventListener("input", () => {
      draft.apiKey = keyIn.value;
      if (draft.clearApiKey && keyIn.value) {
        draft.clearApiKey = false;
        syncKeyState();
      }
    });
    keyRow.appendChild(keyIn);
    if (draft.hasKey) {
      clrBtn = ctx.el("button", "btn ghost sm", draft.clearApiKey ? ctx.t("undoClear") : ctx.t("clearBtn"));
      clrBtn.type = "button";
      clrBtn.addEventListener("click", () => {
        draft.clearApiKey = !draft.clearApiKey;
        if (draft.clearApiKey) {
          draft.apiKey = "";
          keyIn.value = "";
        }
        syncKeyState();
      });
      keyRow.appendChild(clrBtn);
    }
    keyField.appendChild(keyRow);

    grid.appendChild(makeLabeledField(ctx, ctx.t("srcNameLabel"), nameIn));
    grid.appendChild(makeLabeledField(ctx, ctx.t("srcKindLabel"), kindSel));
    grid.appendChild(makeLabeledField(ctx, ctx.t("srcUrlLabel"), urlIn));
    grid.appendChild(keyField);
    form.appendChild(grid);

    const actions = ctx.el("div", "source-edit-actions");
    const cancelBtn = ctx.el("button", "btn ghost sm", ctx.t("cancel"));
    cancelBtn.type = "button";
    cancelBtn.addEventListener("click", () => {
      ctx.state.editingSourceId = "";
      ctx.state.editSourceDraft = null;
      ctx.render();
    });
    const saveBtn = ctx.el("button", "btn primary sm", ctx.t("saveBtn"));
    saveBtn.type = "submit";
    saveBtn.disabled = Boolean(ctx.state.savingSources);
    actions.appendChild(cancelBtn);
    actions.appendChild(saveBtn);
    form.appendChild(actions);

    form.addEventListener("submit", (ev) => {
      ev.preventDefault();
      const updateSource = {
        id: draft.id,
        name: draft.name.trim(),
        kind: draft.kind,
        url: draft.url.trim(),
      };
      if (draft.clearApiKey) updateSource.clearApiKey = true;
      else if (draft.apiKey.trim()) updateSource.apiKey = draft.apiKey.trim();
      ctx.saveSources({ updateSource }).then((ok) => {
        if (!ok) return;
        ctx.state.editingSourceId = "";
        ctx.state.editSourceDraft = null;
        ctx.render();
      });
    });
    surf.appendChild(form);
  }

  function addSourceRow(ctx, surf, src, disabledSet) {
    const r = ctx.el("div", "surface-row is-source-row");
    const rm = ctx.el("div", "row-main");
    const rt = ctx.el("div", "row-title");
    const isDefault = src.origin === "env";
    const displayName = isDefault && (src.name === "Env Indexer" || src.name === "Default Indexer")
      ? ctx.t("srcDefaultName")
      : src.name;
    rt.appendChild(ctx.el("span", "", displayName));
    if (isDefault) rt.appendChild(ctx.el("span", "pill primary", ctx.t("srcDefaultBadge")));
    rt.appendChild(ctx.el("span", "pill", src.kind));
    if (src.hasKey) rt.appendChild(ctx.el("span", "pill ok", ctx.t("apiKeyBadge")));
    rm.appendChild(rt);
    rm.appendChild(ctx.el("div", "row-sub", src.url));
    if (isDefault) rm.appendChild(ctx.el("div", "field-help", ctx.t("srcDefaultHint")));
    const acts = ctx.el("div", "row-actions");
    const isOn = !disabledSet.has(src.id) && src.enabled !== false;
    const sw = ctx.el("label", "switch");
    const cb = ctx.el("input");
    cb.type = "checkbox";
    cb.checked = isOn;
    cb.disabled = Boolean(ctx.state.savingSources);
    cb.addEventListener("change", () => {
      const next = new Set(disabledSet);
      if (cb.checked) next.delete(src.id);
      else next.add(src.id);
      ctx.saveSources({ disabledSourceIds: Array.from(next) });
    });
    sw.appendChild(cb);
    sw.appendChild(ctx.el("span", "switch-track"));
    sw.appendChild(ctx.el("span", "switch-knob"));
    acts.appendChild(sw);
    const isEditing = ctx.state.editingSourceId === src.id;
    if (src.origin === "owner") {
      const editBtn = ctx.el("button", `btn ghost sm${isEditing ? " is-active" : ""}`, ctx.t("edit"));
      editBtn.type = "button";
      editBtn.addEventListener("click", () => {
        if (isEditing) {
          ctx.state.editingSourceId = "";
          ctx.state.editSourceDraft = null;
        } else {
          ctx.state.editingSourceId = src.id;
          ctx.state.editSourceDraft = {
            id: src.id,
            name: src.name || "",
            kind: src.kind || "auto",
            url: src.url || "",
            apiKey: "",
            hasKey: Boolean(src.hasKey),
            clearApiKey: false,
          };
        }
        ctx.render();
      });
      acts.appendChild(editBtn);
      acts.appendChild(ctx.confirmGhostBtn(ctx.t("remove"), () => {
        if (ctx.state.editingSourceId === src.id) {
          ctx.state.editingSourceId = "";
          ctx.state.editSourceDraft = null;
        }
        ctx.saveSources({ removeSourceId: src.id });
      }));
    }
    r.appendChild(rm);
    r.appendChild(acts);
    surf.appendChild(r);
    if (isEditing) renderSourceEditForm(ctx, surf);
  }

  function renderAddSourceDisclosure(ctx, surf) {
    const draft = ctx.state.addSourceDraft;
    const det = ctx.el("details", "disclosure");
    if (ctx.state.addSourceOpen) det.open = true;
    const sum = ctx.el("summary", "", ctx.t("addSource"));
    sum.addEventListener("click", () => { ctx.state.addSourceOpen = !det.open; });
    det.appendChild(sum);
    const body = ctx.el("form", "disclosure-body surface-block");
    const grid = ctx.el("div", "fields");

    const sN = ctx.el("input", "ctrl");
    sN.placeholder = ctx.t("srcNamePh");
    sN.value = draft.name;
    sN.addEventListener("input", () => { draft.name = sN.value; });

    const sK = makeKindSelect(ctx, draft.kind, (v) => { draft.kind = v; });

    const sU = ctx.el("input", "ctrl");
    sU.type = "text";
    sU.inputMode = "url";
    sU.autocomplete = "off";
    sU.spellcheck = false;
    sU.required = true;
    sU.placeholder = ctx.t("srcUrlPh");
    sU.value = draft.url;
    sU.addEventListener("input", () => { draft.url = sU.value; });

    const sKey = ctx.el("input", "ctrl");
    sKey.type = "password";
    sKey.autocomplete = "off";
    sKey.spellcheck = false;
    sKey.setAttribute("data-1p-ignore", "true");
    sKey.setAttribute("data-lpignore", "true");
    sKey.placeholder = ctx.t("srcKeyPh");
    sKey.value = draft.apiKey;
    sKey.addEventListener("input", () => { draft.apiKey = sKey.value; });

    grid.appendChild(makeLabeledField(ctx, ctx.t("srcNameLabel"), sN));
    grid.appendChild(makeLabeledField(ctx, ctx.t("srcKindLabel"), sK));
    grid.appendChild(makeLabeledField(ctx, ctx.t("srcUrlLabel"), sU));
    grid.appendChild(makeLabeledField(ctx, ctx.t("srcKeyLabel"), sKey));

    const addBtn = ctx.el("button", "btn primary sm", ctx.t("addBtn"));
    addBtn.type = "submit";
    addBtn.style.marginTop = "14px";
    addBtn.disabled = Boolean(ctx.state.savingSources);
    body.appendChild(grid);
    body.appendChild(addBtn);
    body.addEventListener("submit", (ev) => {
      ev.preventDefault();
      const addSource = { name: draft.name.trim(), kind: draft.kind, url: draft.url.trim() };
      if (draft.apiKey.trim()) addSource.apiKey = draft.apiKey.trim();
      ctx.saveSources({ addSource }).then((ok) => {
        if (!ok) return;
        ctx.state.addSourceDraft = { name: "", kind: "torznab", url: "", apiKey: "" };
        ctx.state.addSourceOpen = false;
        ctx.render();
      });
    });
    det.appendChild(body);
    surf.appendChild(det);
  }

  function renderSearchTab(ctx, panel) {
    const data = ctx.state.sources || {};
    const sources = data.sources || [];
    const disabledSet = new Set(data.disabledSourceIds || []);
    const sIdx = ctx.el("section", "section");
    const hIdx = ctx.el("div", "sec-head");
    hIdx.appendChild(ctx.el("span", "sec-label", ctx.t("secIndexers")));
    hIdx.appendChild(ctx.el("span", "sec-hint", ctx.t("secIndexersHint")));
    sIdx.appendChild(hIdx);

    const surf = ctx.el("div", "surface");
    if (!sources.length) surf.appendChild(ctx.el("div", "empty-state", ctx.t("noSources")));
    for (let i = 0; i < sources.length; i++) addSourceRow(ctx, surf, sources[i], disabledSet);

    renderAddSourceDisclosure(ctx, surf);
    sIdx.appendChild(surf);
    panel.appendChild(sIdx);
  }

  window.BitLumenViews = { renderConnectTab, renderSearchTab };
})();
