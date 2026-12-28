(() => {
  const DAY_MS = 86_400_000;
  const local = { approveNotes: {}, editingGroupId: "", editDraft: "", inactiveOpen: false };

  function queryPairCode() {
    try {
      const code = new URLSearchParams(window.location.search).get("code");
      return code ? code.trim().toUpperCase() : "";
    } catch (_err) {
      // Malformed query string should not block panel rendering.
      return "";
    }
  }

  function clearPairCodeQuery() {
    try {
      const u = new URL(window.location.href);
      if (u.searchParams.has("code")) {
        u.searchParams.delete("code");
        window.history.replaceState({}, "", u.toString());
      }
    } catch (_err) {
      // Restricted history contexts are ignored safely.
    }
  }

  function normCode(raw) {
    return String(raw || "").toUpperCase().replace(/[^A-Z0-9]/g, "");
  }

  function deviceIcon(kind, label) {
    if (kind === "desktop" || kind === "phone" || kind === "tablet" || kind === "tv") return kind;
    const s = String(label || "").toLowerCase();
    if (s.indexOf("ipad") >= 0 || s.indexOf("tablet") >= 0) return "tablet";
    if (s.indexOf("iphone") >= 0 || s.indexOf("android ·") >= 0) return "phone";
    if (/firefox|chrome|safari|edge|opera|macos|windows|linux/.test(s)) return "desktop";
    return "tv";
  }

  function formatActivity(ctx, ts, now) {
    if (!ts) return "";
    const diff = Math.max(0, now - ts);
    if (diff < 60_000) return ctx.t("devNow");
    if (diff < 3_600_000) return ctx.t("devMinAgo")(Math.floor(diff / 60_000));
    if (diff < DAY_MS) return ctx.t("devHourAgo")(Math.floor(diff / 3_600_000));
    return ctx.t("devDayAgo")(Math.floor(diff / DAY_MS));
  }

  function formatShortDate(ctx, ts) {
    if (!ts) return "";
    try {
      const loc = ctx.state.lang === "ru" ? "ru-RU" : "en-US";
      return new Intl.DateTimeFormat(loc, { day: "numeric", month: "short" }).format(new Date(ts));
    } catch (_err) {
      // Fallback for runtimes lacking Intl locale data.
      return new Date(ts).toISOString().slice(0, 10);
    }
  }

  function approveOrDeny(ctx, { endpoint, code, groupName, msgKey, btns }) {
    for (let i = 0; i < btns.length; i++) btns[i].disabled = true;
    const payload = groupName ? { code, groupName } : { code };
    return ctx
      .postJson(endpoint, payload)
      .then(() => {
        delete local.approveNotes[code];
        if (normCode(queryPairCode()) === normCode(code)) clearPairCodeQuery();
        ctx.showToast(ctx.t(msgKey));
        return ctx.refreshAll();
      })
      .catch((err) => {
        // Surface backend error to the user via toast.
        for (let i = 0; i < btns.length; i++) btns[i].disabled = false;
        ctx.showToast(String(err.message || err), true);
      });
  }

  function renderSpotlightCard(ctx, shell, entry, dupTag) {
    const box = ctx.el("section", "spotlight");
    const top = ctx.el("div", "spot-top");
    const who = ctx.el("div", "spot-who");
    const ico = ctx.el("span", "spot-icon");
    ico.appendChild(ctx.iconSvg(deviceIcon(entry.kind, entry.label), 17));
    const txt = ctx.el("div");
    txt.appendChild(ctx.el("div", "spot-title", entry.label));
    txt.appendChild(ctx.el("div", "spot-sub", ctx.t("pairSub")));
    if (entry.lastIp || dupTag) {
      const meta = ctx.el("div", "spot-meta");
      if (entry.lastIp) {
        const netText = entry.isLan ? `${ctx.t("devLan")} · ${entry.lastIp}` : entry.lastIp;
        meta.appendChild(ctx.el("span", `pill${entry.isLan ? " ok" : ""}`, netText));
      }
      if (dupTag) meta.appendChild(ctx.el("span", "pill warn", ctx.t("pairDupDevice")));
      txt.appendChild(meta);
    }
    who.appendChild(ico);
    who.appendChild(txt);
    top.appendChild(who);
    top.appendChild(ctx.el("span", "pair-code", entry.formattedCode));
    box.appendChild(top);

    const acts = ctx.el("div", "spot-actions");
    const noteIn = ctx.el("input", "ctrl spot-note-input");
    noteIn.type = "text";
    noteIn.maxLength = 64;
    noteIn.placeholder = ctx.t("pairNotePh");
    noteIn.value = local.approveNotes[entry.code] || "";
    noteIn.addEventListener("input", () => { local.approveNotes[entry.code] = noteIn.value; });
    const noBtn = ctx.el("button", "btn ghost sm", ctx.t("deny"));
    noBtn.type = "button";
    const okBtn = ctx.el("button", "btn primary sm", ctx.t("approve"));
    okBtn.type = "button";
    const btns = [noBtn, okBtn];
    noBtn.addEventListener("click", () => approveOrDeny(ctx, { endpoint: "/api/local/device/deny", code: entry.code, msgKey: "pairDenied", btns }));
    okBtn.addEventListener("click", () => {
      const groupName = (local.approveNotes[entry.code] || "").trim();
      approveOrDeny(ctx, { endpoint: "/api/local/device/approve", code: entry.code, groupName, msgKey: "pairApproved", btns });
    });
    acts.appendChild(noteIn);
    acts.appendChild(noBtn);
    acts.appendChild(okBtn);
    box.appendChild(acts);
    shell.appendChild(box);
  }

  function pendingEntry(p) {
    const fc = p.formattedCode || p.userCode;
    return {
      code: p.userCode,
      formattedCode: fc,
      label: `${p.label || "TV"} · ${fc}`,
      kind: p.kind,
      lastIp: p.lastIp,
      isLan: p.isLan,
      deviceKeyTag: p.deviceKeyTag,
    };
  }

  function renderSpotlight(ctx, shell) {
    const queryCode = queryPairCode();
    const queryNorm = normCode(queryCode);
    const devState = ctx.state.devices || {};
    const pending = devState.pending || [];
    const activeTags = new Set((devState.devices || []).map((d) => d.deviceKeyTag).filter(Boolean));
    const cards = [];
    const added = new Set();

    if (queryNorm) {
      const matched = pending.find((p) => normCode(p.userCode) === queryNorm);
      if (matched) added.add(matched);
      cards.push(matched ? pendingEntry(matched) : { code: queryCode, formattedCode: queryCode, label: ctx.t("pairTitle") });
    }
    for (let i = 0; i < pending.length; i++) {
      if (!added.has(pending[i])) cards.push(pendingEntry(pending[i]));
    }
    for (let i = 0; i < cards.length; i++) {
      const dup = Boolean(cards[i].deviceKeyTag && activeTags.has(cards[i].deviceKeyTag));
      renderSpotlightCard(ctx, shell, cards[i], dup);
    }
  }

  function buildClusters(ctx, devState) {
    const devices = devState.devices || [];
    const groupsMeta = devState.groups || [];
    const byId = new Map();
    for (let i = 0; i < groupsMeta.length; i++) {
      byId.set(groupsMeta[i].id, Object.assign({ devices: [] }, groupsMeta[i]));
    }
    for (let i = 0; i < devices.length; i++) {
      const d = devices[i];
      const gid = d.groupId || d.id;
      let g = byId.get(gid);
      if (!g) {
        g = {
          id: gid,
          name: null,
          canRename: false,
          createdAt: d.createdAt,
          lastSeenAt: d.lastSeenAt || d.createdAt || 0,
          devices: [],
        };
        byId.set(gid, g);
      }
      g.devices.push(d);
    }
    const clusters = Array.from(byId.values()).filter((g) => g.devices.length > 0);
    clusters.sort((a, b) => (b.lastSeenAt || 0) - (a.lastSeenAt || 0));
    const tagPeers = new Map();
    for (let i = 0; i < clusters.length; i++) {
      const g = clusters[i];
      g.displayName = g.name || ctx.t("accessSince")(formatShortDate(ctx, g.createdAt));
      for (let j = 0; j < g.devices.length; j++) {
        const tag = g.devices[j].deviceKeyTag;
        if (!tag) continue;
        if (!tagPeers.has(tag)) tagPeers.set(tag, []);
        const list = tagPeers.get(tag);
        if (!list.some((item) => item.id === g.id)) {
          list.push({ id: g.id, name: g.name || "", displayName: g.displayName });
        }
      }
    }
    return { clusters, tagPeers };
  }

  function otherGroupsBadge(ctx, peers, groupId) {
    const others = (peers || []).filter((p) => p.id !== groupId);
    if (!others.length) return null;
    const text = others.length === 1 && others[0].name
      ? ctx.t("devAlsoNamed")(others[0].name)
      : ctx.t("devAlsoOther")(others.length);
    const pill = ctx.el("span", "pill", text);
    pill.title = ctx.t("devSameDevice")(others.map((p) => p.displayName).join(", "));
    return pill;
  }

  function makeEditBtn(ctx, group, showText) {
    const hasName = Boolean(group.name);
    const title = ctx.t(hasName ? "renameGroup" : "nameGroup");
    const btn = ctx.el("button", showText ? "btn ghost sm dev-name-btn" : "btn icon-btn ghost sm");
    btn.type = "button";
    btn.title = title;
    btn.setAttribute("aria-label", title);
    btn.appendChild(ctx.iconSvg("edit", showText ? 13 : 14));
    if (showText) btn.appendChild(ctx.el("span", "", title));
    btn.addEventListener("click", () => {
      local.editingGroupId = group.id;
      local.editDraft = group.name || "";
      ctx.render();
    });
    return btn;
  }

  function renderDeviceRow(ctx, surf, d, meta) {
    const group = meta.group;
    const lastSeen = d.lastSeenAt || d.createdAt || 0;
    const isStale = Boolean(meta.cutoff && lastSeen < meta.cutoff);
    const isFresh = Boolean(lastSeen && meta.now - lastSeen < DAY_MS);
    const row = ctx.el("div", `surface-row is-device-row${isStale ? " is-stale" : ""}`);
    const lead = ctx.el("div", "row-leading");
    const ico = ctx.el("span", `row-icon${isFresh ? " is-ok" : ""}`);
    ico.appendChild(ctx.iconSvg(deviceIcon(d.kind, d.label), 15));

    const rm = ctx.el("div", "row-main");
    const rt = ctx.el("div", "row-title");
    rt.appendChild(ctx.el("span", "", d.label || "TV"));
    const dupPill = d.deviceKeyTag ? otherGroupsBadge(ctx, meta.tagPeers.get(d.deviceKeyTag), group.id) : null;
    if (dupPill) rt.appendChild(dupPill);
    rm.appendChild(rt);

    const sub = ctx.el("div", "row-sub tnum");
    const parts = [];
    const seenTxt = formatActivity(ctx, lastSeen, meta.now);
    if (seenTxt) parts.push(seenTxt);
    if (d.isLan) parts.push(ctx.t("devLan"));
    else if (d.lastIp) parts.push(d.lastIp);
    const addedTxt = formatShortDate(ctx, d.createdAt);
    if (addedTxt) parts.push(ctx.t("devAdded")(addedTxt));
    sub.textContent = parts.join(" · ") || d.id;
    if (d.isLan && d.lastIp) sub.title = d.lastIp;
    rm.appendChild(sub);

    lead.appendChild(ico);
    lead.appendChild(rm);
    row.appendChild(lead);

    const revokeBtn = ctx.confirmGhostBtn(ctx.t("disconnect"), () => {
      ctx
        .postJson("/api/local/device/revoke", { id: d.id })
        .then(() => { ctx.showToast(ctx.t("disconnected")); return ctx.refreshAll(); })
        .catch((err) => { ctx.showToast(String(err.message || err), true); });
    });
    if (!meta.hasHeader && group.canRename) {
      const acts = ctx.el("div", "row-actions");
      acts.appendChild(makeEditBtn(ctx, group, false));
      acts.appendChild(revokeBtn);
      row.appendChild(acts);
    } else {
      row.appendChild(revokeBtn);
    }
    surf.appendChild(row);
  }

  function renderGroupHeader(ctx, surf, group) {
    const head = ctx.el("div", "dev-group-head");
    if (local.editingGroupId === group.id) {
      const form = ctx.el("form", "dev-rename-form");
      const inp = ctx.el("input", "ctrl");
      inp.type = "text";
      inp.maxLength = 64;
      inp.placeholder = ctx.t("groupNamePh");
      inp.value = local.editDraft;
      inp.addEventListener("input", () => { local.editDraft = inp.value; });
      const saveBtn = ctx.el("button", "btn primary sm", ctx.t("saveBtn"));
      saveBtn.type = "submit";
      const cancelBtn = ctx.el("button", "btn ghost sm", ctx.t("cancel"));
      cancelBtn.type = "button";
      cancelBtn.addEventListener("click", () => { local.editingGroupId = ""; ctx.render(); });
      form.appendChild(inp);
      form.appendChild(saveBtn);
      form.appendChild(cancelBtn);
      form.addEventListener("submit", (ev) => {
        ev.preventDefault();
        ctx
          .postJson("/api/local/group/rename", { groupId: group.id, name: local.editDraft.trim() })
          .then(() => { local.editingGroupId = ""; ctx.showToast(ctx.t("groupRenamed")); return ctx.refreshAll(); })
          .catch((err) => { ctx.showToast(String(err.message || err), true); });
      });
      head.appendChild(form);
      surf.appendChild(head);
      window.requestAnimationFrame(() => inp.focus());
      return;
    }

    const left = ctx.el("div", "dev-group-title");
    left.appendChild(ctx.el("span", "dev-group-name", group.displayName));
    left.appendChild(ctx.el("span", "pill tnum", ctx.t("devicesCount")(group.devices.length)));
    if (group.canRename) left.appendChild(makeEditBtn(ctx, group, !group.name));
    head.appendChild(left);

    if (group.devices.length >= 2) {
      head.appendChild(
        ctx.confirmGhostBtn(ctx.t("disconnectGroup"), () => {
          ctx
            .postJson("/api/local/group/revoke", { groupId: group.id })
            .then(() => { ctx.showToast(ctx.t("groupDisconnected")); return ctx.refreshAll(); })
            .catch((err) => { ctx.showToast(String(err.message || err), true); });
        }),
      );
    }
    surf.appendChild(head);
  }

  function renderCluster(ctx, parent, group, meta) {
    const surf = ctx.el("div", "surface dev-group");
    const hasHeader = group.devices.length >= 2 || Boolean(group.name) || local.editingGroupId === group.id;
    if (hasHeader) renderGroupHeader(ctx, surf, group);
    const rowMeta = Object.assign({ group, hasHeader }, meta);
    for (let i = 0; i < group.devices.length; i++) renderDeviceRow(ctx, surf, group.devices[i], rowMeta);
    parent.appendChild(surf);
  }

  function renderDevicesSection(ctx, panel) {
    const devState = ctx.state.devices || {};
    const devices = devState.devices || [];
    const inactiveDays = devState.inactiveDays || 14;
    const now = devState.serverNow || Date.now();
    const cutoff = now - inactiveDays * DAY_MS;

    const sDev = ctx.el("section", "section");
    const hDev = ctx.el("div", "sec-head");
    hDev.appendChild(ctx.el("span", "sec-label", `${ctx.t("secDevices")} · ${devices.length}`));
    hDev.appendChild(ctx.el("span", "sec-hint", ctx.t("secDevicesHint")));
    sDev.appendChild(hDev);

    if (!devices.length) {
      const empty = ctx.el("div", "surface");
      empty.appendChild(ctx.el("div", "empty-state", ctx.t("noDevices")));
      sDev.appendChild(empty);
      panel.appendChild(sDev);
      return;
    }

    const { clusters, tagPeers } = buildClusters(ctx, devState);
    const meta = { now, cutoff, tagPeers };
    const activeGroups = clusters.filter((g) => (g.lastSeenAt || 0) >= cutoff);
    const inactiveGroups = clusters.filter((g) => (g.lastSeenAt || 0) < cutoff);

    if (activeGroups.length) {
      const stack = ctx.el("div", "dev-groups");
      for (let i = 0; i < activeGroups.length; i++) renderCluster(ctx, stack, activeGroups[i], meta);
      sDev.appendChild(stack);
    } else if (inactiveGroups.length) {
      const empty = ctx.el("div", "surface");
      empty.appendChild(ctx.el("div", "empty-state", ctx.t("noActiveDevices")));
      sDev.appendChild(empty);
    }

    if (inactiveGroups.length) {
      const inactiveCount = inactiveGroups.reduce((acc, g) => acc + g.devices.length, 0);
      const wrap = ctx.el("div", "surface dev-inactive-wrap");
      const det = ctx.el("details", "disclosure");
      if (local.inactiveOpen || !activeGroups.length) det.open = true;
      const sum = ctx.el("summary", "", ctx.t("inactiveGroup")(inactiveDays, inactiveCount));
      sum.addEventListener("click", () => { local.inactiveOpen = !det.open; });
      det.appendChild(sum);

      const body = ctx.el("div", "disclosure-body dev-inactive-body");
      const bar = ctx.el("div", "dev-inactive-bar");
      bar.appendChild(ctx.el("span", "sec-hint", ctx.t("inactiveHint")));
      const pruneBtn = ctx.el("button", "btn ghost-danger sm", ctx.t("pruneInactive"));
      pruneBtn.type = "button";
      pruneBtn.addEventListener("click", () => {
        ctx.openConfirmDialog({
          title: ctx.t("pruneTitle")(inactiveCount),
          text: ctx.t("pruneDesc"),
          confirmLabel: ctx.t("pruneInactive"),
          onConfirm: () =>
            ctx
              .postJson("/api/local/devices/prune", { olderThanDays: inactiveDays })
              .then((res) => {
                ctx.showToast(ctx.t("prunedDone")(res.revoked || inactiveCount));
                return ctx.refreshAll();
              })
              .catch((err) => { ctx.showToast(String(err.message || err), true); }),
        });
      });
      bar.appendChild(pruneBtn);
      body.appendChild(bar);

      const stack = ctx.el("div", "dev-groups is-inactive");
      for (let i = 0; i < inactiveGroups.length; i++) renderCluster(ctx, stack, inactiveGroups[i], meta);
      body.appendChild(stack);
      det.appendChild(body);
      wrap.appendChild(det);
      sDev.appendChild(wrap);
    }
    panel.appendChild(sDev);
  }

  window.BitLumenDevices = { renderSpotlight, renderDevicesSection };
})();
