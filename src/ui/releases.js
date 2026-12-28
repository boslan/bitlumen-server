(() => {
  function formatBytes(bytes) {
    if (!bytes || bytes <= 0) return "0 B";
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    const idx = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)));
    return `${(bytes / Math.pow(1024, idx)).toFixed(idx > 1 ? 1 : 0)} ${units[idx]}`;
  }

  function formatSpeed(bytesPerSec) {
    if (!bytesPerSec || bytesPerSec <= 0) return "0 KB/s";
    if (bytesPerSec >= 1024 * 1024) return `${(bytesPerSec / (1024 * 1024)).toFixed(1)} MB/s`;
    return `${Math.round(bytesPerSec / 1024)} KB/s`;
  }

  function stopTask(ctx, hash) {
    return ctx
      .deleteReq(`/api/local/tasks/${encodeURIComponent(hash)}`)
      .then(() => {
        ctx.showToast(ctx.t("taskStopped"));
        return ctx.refreshAll();
      })
      .catch((err) => {
        // Show removal failure without dropping user scroll state.
        ctx.showToast(String(err.message || err), true);
      });
  }

  function buildTaskRow(ctx, r) {
    const row = ctx.el("div", "release-row is-active");
    const ico = ctx.el("span", "row-icon is-ok");
    ico.appendChild(ctx.iconSvg("play", 14));
    row.appendChild(ico);
    const rm = ctx.el("div", "release-main");
    rm.appendChild(ctx.el("div", "release-title", r.title || r.hash));
    const meta = ctx.el("div", "release-meta tnum");
    const spd = formatSpeed(r.downloadSpeed);
    meta.appendChild(ctx.el("span", "meta-mobile-metric is-live", spd));
    const parts = [formatBytes(r.size), `peers ${r.activePeers || 0}/${r.connectedSeeders || 0}`];
    if (r.idleSec > 0 && !r.activeReaders) parts.push(ctx.t("taskIdleSec")(r.idleSec));
    meta.appendChild(ctx.el("span", "", parts.join(" · ")));
    meta.appendChild(ctx.el("span", "meta-hash", String(r.hash || "").slice(0, 10)));
    rm.appendChild(meta);
    row.appendChild(rm);
    row.appendChild(ctx.el("span", "release-metric is-live tnum", spd));
    row.appendChild(ctx.confirmTrashBtn(ctx.t("stopTask"), () => stopTask(ctx, r.hash)));
    return row;
  }

  function collectTasks(ctx) {
    const tasks = ctx.state.tasks || [];
    const q = ctx.state.query.trim().toLowerCase();
    const matches = (r) => !q || (r.title || "").toLowerCase().indexOf(q) >= 0 || (r.hash || "").toLowerCase().indexOf(q) >= 0;
    return { shown: tasks.filter(matches), total: tasks.length };
  }

  function drawList(ctx, body) {
    body.textContent = "";
    const data = collectTasks(ctx);
    if (!data.shown.length) {
      body.appendChild(ctx.el("div", "empty-state", ctx.state.query ? ctx.t("nothingFound") : ctx.t("noTasks")));
      return;
    }
    const div = ctx.el("div", "group-divider is-live");
    div.appendChild(ctx.el("span", "", `${ctx.t("groupTasks")} · ${data.shown.length}`));
    body.appendChild(div);
    for (let i = 0; i < data.shown.length; i++) body.appendChild(buildTaskRow(ctx, data.shown[i]));
  }

  function renderReleasesTab(ctx, panel) {
    const data = collectTasks(ctx);
    const sec = ctx.el("section", "section is-cache-section");
    const surf = ctx.el("div", "surface is-cache-surface");
    const bar = ctx.el("div", "search-bar");
    const sf = ctx.el("div", "search-field");
    const ico = ctx.el("span", "search-ico");
    ico.appendChild(ctx.iconSvg("search", 15));
    const inp = ctx.el("input", "search-input");
    inp.type = "search";
    inp.placeholder = ctx.t("searchPlaceholder");
    inp.value = ctx.state.query;
    sf.appendChild(ico);
    sf.appendChild(inp);
    bar.appendChild(sf);

    const right = ctx.el("div", "row-actions");
    const body = ctx.el("div", "cache-scroll");
    right.appendChild(ctx.el("span", "kbd", "/"));
    const clr = ctx.el("button", "btn ghost-danger sm", ctx.t("stopAllTasks"));
    clr.type = "button";
    clr.disabled = data.total === 0;
    clr.addEventListener("click", () => {
      const hashes = (ctx.state.tasks || []).map((k) => k.hash);
      ctx.openConfirmDialog({
        title: ctx.t("stopAllTitle")(hashes.length),
        text: ctx.t("stopAllDesc"),
        confirmLabel: ctx.t("stopAllTasks"),
        onConfirm: () =>
          Promise.all(hashes.map((h) => ctx.deleteReq(`/api/local/tasks/${encodeURIComponent(h)}`)))
            .then(() => {
              ctx.showToast(ctx.t("taskStopped"));
              return ctx.refreshAll();
            })
            .catch((err) => {
              // Surface bulk stop failure in toast.
              ctx.showToast(String(err.message || err), true);
            }),
      });
    });
    right.appendChild(clr);
    bar.appendChild(right);
    surf.appendChild(bar);
    surf.appendChild(body);
    sec.appendChild(surf);
    panel.appendChild(sec);

    inp.addEventListener("input", () => {
      ctx.state.query = inp.value;
      drawList(ctx, body);
    });
    drawList(ctx, body);
  }

  window.BitLumenReleases = { renderReleasesTab };
})();
