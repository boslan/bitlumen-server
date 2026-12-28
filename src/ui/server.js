(() => {
  function syncDraft(state, data) {
    const net = data.network || {};
    const s = data.settings || {};
    state.draft = {
      networkMode: net.mode || "coordinator",
      coordSource: (net.coordinatorUrl || "").indexOf("acme.bitlumen.org") >= 0 ? "official" : "custom",
      coordinatorUrl: net.coordinatorUrl || "https://acme.bitlumen.org",
      directDomain: net.directDomain || "d.bitlumen.org",
      customUrl: net.customUrl || "",
      httpsVia: net.httpsVia || "proxy",
      tlsCertFile: net.tlsCertFile || "",
      tlsKeyFile: net.tlsKeyFile || "",
      listenPort: net.configuredPort || data.port || 8090,
      dlLimit: s.downloadRateLimit || 0,
      ulLimit: s.uploadRateLimit || 0,
      connsLimit: s.connectionsLimit || 100,
    };
    state.dirty = false;
  }

  function submitDraft(ctx) {
    const d = ctx.state.draft;
    const patch = {
      networkMode: d.networkMode,
      coordinatorUrl: d.networkMode === "coordinator" ? (d.coordSource === "official" ? "" : d.coordinatorUrl.trim()) : "",
      directDomain: d.networkMode === "coordinator" && d.coordSource === "custom" ? d.directDomain.trim() : "",
      customUrl: d.networkMode === "custom" ? d.customUrl.trim() : "",
      httpsVia: d.networkMode === "custom" ? d.httpsVia : "proxy",
      tlsCertFile: d.networkMode === "custom" && d.httpsVia === "certs" ? d.tlsCertFile.trim() : "",
      tlsKeyFile: d.networkMode === "custom" && d.httpsVia === "certs" ? d.tlsKeyFile.trim() : "",
      listenPort: Number(d.listenPort) || 8090,
      downloadRateLimit: Number(d.dlLimit) || 0,
      uploadRateLimit: Number(d.ulLimit) || 0,
      connectionsLimit: Number(d.connsLimit) || 100,
    };
    return ctx.saveConfig(patch);
  }

  function txtCtrl(ctx, lbl, key, ph) {
    const f = ctx.el("label", "field");
    f.appendChild(ctx.el("span", "field-label", lbl));
    const inp = ctx.el("input", "ctrl");
    inp.placeholder = ph || "";
    inp.value = ctx.state.draft[key] || "";
    inp.addEventListener("input", () => {
      ctx.state.draft[key] = inp.value;
      ctx.state.dirty = true;
    });
    f.appendChild(inp);
    return f;
  }

  function renderPortDisclosure(ctx, surf, netStatus) {
    const d = ctx.state.draft;
    const status = ctx.state.status || {};
    const det = ctx.el("details", "disclosure");
    det.style.borderTop = "1px solid var(--line)";
    if (ctx.state.portOpen) det.open = true;
    const sum = ctx.el("summary");
    sum.appendChild(ctx.el("span", "", ctx.t("netPortTitle")));
    const hint = ctx.el("span", "disclosure-summary-hint tnum", ctx.t("netPortSummary")(d.listenPort, d.networkMode));
    sum.appendChild(hint);
    sum.addEventListener("click", () => { ctx.state.portOpen = !det.open; });
    det.appendChild(sum);

    const body = ctx.el("div", "disclosure-body surface-block");
    const pf = ctx.el("div", "field");
    pf.appendChild(ctx.el("label", "", ctx.t("netPortLabel")));
    const box = ctx.el("div", "input-box");
    const pIn = ctx.el("input", "ctrl tnum");
    pIn.type = "number";
    pIn.min = "1";
    pIn.max = "65535";
    pIn.value = String(d.listenPort);
    box.appendChild(pIn);
    pf.appendChild(box);
    const pr = ctx.el("div", "presets");
    [[443, ctx.t("netPortPreset443")], [8090, ctx.t("netPortPreset8090")], [8443, "8443"]].forEach(([p, lbl]) => {
      const chip = ctx.el("button", `pill pill-btn${d.listenPort === p ? " primary" : ""}`, lbl);
      chip.type = "button";
      chip.addEventListener("click", () => {
        d.listenPort = p;
        ctx.state.portOpen = true;
        ctx.state.dirty = true;
        ctx.render();
      });
      pr.appendChild(chip);
    });
    pIn.addEventListener("input", () => {
      const parsed = parseInt(pIn.value, 10);
      if (!Number.isFinite(parsed) || parsed < 1 || parsed > 65535) return;
      d.listenPort = parsed;
      ctx.state.dirty = true;
      hint.textContent = ctx.t("netPortSummary")(parsed, d.networkMode);
    });
    pf.appendChild(pr);
    pf.appendChild(ctx.el("p", "field-help", ctx.t("netPortHelp")(netStatus.runningPort || status.port || 8090)));
    body.appendChild(pf);
    det.appendChild(body);
    surf.appendChild(det);
  }

  function renderNetworkSection(ctx, panel) {
    const d = ctx.state.draft;
    const status = ctx.state.status || {};
    const netStatus = status.network || {};
    const sNet = ctx.el("section", "section");
    sNet.id = "sec-network";
    const hNet = ctx.el("div", "sec-head");
    hNet.appendChild(ctx.el("span", "sec-label", ctx.t("secNetwork")));
    hNet.appendChild(ctx.el("span", "sec-hint", ctx.t("secNetworkHint")));
    sNet.appendChild(hNet);

    const surf = ctx.el("div", "surface");
    const body = ctx.el("div", "surface-block");
    body.appendChild(ctx.el("p", "net-lead", ctx.t("netLead")));
    const top = ctx.el("div", "addr-top");
    const seg = ctx.el("div", "seg");
    [["coordinator", ctx.t("netModeCoord")], ["custom", ctx.t("netModeCustom")], ["ip", ctx.t("netModeIp")]].forEach(([id, lbl]) => {
      const b = ctx.el("button", `seg-btn${d.networkMode === id ? " active" : ""}`, lbl);
      b.type = "button";
      b.addEventListener("click", () => { d.networkMode = id; ctx.state.dirty = true; ctx.render(); });
      seg.appendChild(b);
    });
    const infoBtn = ctx.el("button", `info-toggle${ctx.state.netInfoOpen ? " active" : ""}`);
    infoBtn.type = "button";
    infoBtn.appendChild(ctx.iconSvg("info", 14));
    infoBtn.appendChild(ctx.el("span", "", ctx.t("netInfoBtn")));
    infoBtn.addEventListener("click", () => { ctx.state.netInfoOpen = !ctx.state.netInfoOpen; ctx.render(); });
    top.appendChild(seg);
    top.appendChild(infoBtn);
    body.appendChild(top);

    if (ctx.state.netInfoOpen) {
      const box = ctx.el("div", "net-info-panel");
      const msgKey = d.networkMode === "coordinator" ? "netInfoCoord" : d.networkMode === "custom" ? "netInfoCustom" : "netInfoIp";
      box.appendChild(ctx.el("p", "", ctx.t(msgKey)));
      body.appendChild(box);
    }

    if (d.networkMode === "coordinator") {
      const pre = ctx.el("div", "net-presets");
      [["official", ctx.t("netCoordOfficial")], ["custom", ctx.t("netCoordCustom")]].forEach(([src, lbl]) => {
        const b = ctx.el("button", `pill pill-btn${d.coordSource === src ? " primary" : ""}`, lbl);
        b.type = "button";
        b.addEventListener("click", () => {
          d.coordSource = src;
          if (src === "official") { d.coordinatorUrl = "https://acme.bitlumen.org"; d.directDomain = "d.bitlumen.org"; }
          ctx.state.dirty = true;
          ctx.render();
        });
        pre.appendChild(b);
      });
      body.appendChild(pre);
      if (d.coordSource === "official") {
        body.appendChild(ctx.el("p", "net-subhint", ctx.t("netCoordOfficialHint")));
      } else {
        const grid = ctx.el("div", "fields");
        grid.appendChild(txtCtrl(ctx, ctx.t("netCoordUrl"), "coordinatorUrl", "https://acme.example.org"));
        grid.appendChild(txtCtrl(ctx, ctx.t("netDirectDomain"), "directDomain", "d.example.org"));
        body.appendChild(grid);
        const guideHint = ctx.el("p", "net-subhint");
        const guideLink = ctx.el("a", "net-guide-link", ctx.t("netCoordGuideLink"));
        guideLink.href = "https://bitlumen.org/coordinator/";
        guideLink.target = "_blank";
        guideLink.rel = "noopener noreferrer";
        guideHint.appendChild(guideLink);
        body.appendChild(guideHint);
      }
    } else if (d.networkMode === "custom") {
      body.appendChild(txtCtrl(ctx, ctx.t("netCustomUrlLabel"), "customUrl", "https://media.example.com"));
      const sub = ctx.el("div", "net-subchoice");
      sub.appendChild(ctx.el("div", "field-label", ctx.t("netCustomVia")));
      const via = ctx.el("div", "seg");
      [["proxy", ctx.t("netViaProxy")], ["certs", ctx.t("netViaCerts")]].forEach(([v, lbl]) => {
        const b = ctx.el("button", `seg-btn${d.httpsVia === v ? " active" : ""}`, lbl);
        b.type = "button";
        b.addEventListener("click", () => { d.httpsVia = v; ctx.state.dirty = true; ctx.render(); });
        via.appendChild(b);
      });
      sub.appendChild(via);
      if (d.httpsVia === "proxy") {
        sub.appendChild(ctx.el("p", "net-subhint", ctx.t("netViaProxyHint")));
      } else {
        const grid = ctx.el("div", "fields");
        grid.style.marginTop = "12px";
        grid.appendChild(txtCtrl(ctx, ctx.t("netCertPath"), "tlsCertFile", "/etc/ssl/cert.pem"));
        grid.appendChild(txtCtrl(ctx, ctx.t("netKeyPath"), "tlsKeyFile", "/etc/ssl/key.pem"));
        sub.appendChild(grid);
      }
      body.appendChild(sub);
    }

    if (netStatus.restartRequired) {
      body.appendChild(ctx.el("div", "restart-note", ctx.t("restartNeeded")(netStatus.runningPort || status.port, netStatus.configuredPort)));
    }
    surf.appendChild(body);
    renderPortDisclosure(ctx, surf, netStatus);
    sNet.appendChild(surf);
    panel.appendChild(sNet);
  }

  function renderAccessSection(ctx, panel) {
    const status = ctx.state.status || {};
    const sAcc = ctx.el("section", "section");
    const hAcc = ctx.el("div", "sec-head");
    hAcc.appendChild(ctx.el("span", "sec-label", ctx.t("secAccess")));
    hAcc.appendChild(ctx.el("span", "sec-hint", ctx.t("secAccessHint")));
    sAcc.appendChild(hAcc);
    const accSurf = ctx.el("div", "surface");
    const accBody = ctx.el("div", "surface-block");
    accBody.appendChild(ctx.el("p", "net-lead", ctx.t("accessLead")));

    const pForm = ctx.el("form", "pass-form");
    pForm.method = "post";
    pForm.action = "/api/local/config";
    const userIn = ctx.el("input", "sr-only");
    userIn.type = "text";
    userIn.name = "username";
    userIn.autocomplete = "username";
    userIn.value = "owner";
    userIn.readOnly = true;
    userIn.tabIndex = -1;
    userIn.setAttribute("aria-hidden", "true");
    pForm.appendChild(userIn);

    const fP = ctx.el("div", "field");
    const pL = ctx.el("label", "field-label");
    pL.htmlFor = "owner-new-password";
    pL.appendChild(ctx.el("span", "", ctx.t("authPass")));
    pL.appendChild(ctx.el("span", status.hasPassword ? "pill ok" : "pill", status.hasPassword ? ctx.t("passSet") : ctx.t("passUnset")));
    fP.appendChild(pL);
    const pRow = ctx.el("div", "input-row");
    const pIn = ctx.el("input", "ctrl");
    pIn.id = "owner-new-password";
    pIn.name = "password";
    pIn.type = "password";
    pIn.autocomplete = "new-password";
    pIn.placeholder = ctx.t("keepEmpty");
    const pSave = ctx.el("button", "btn primary sm", ctx.t("passUpdateBtn"));
    pSave.type = "submit";
    pSave.disabled = true;
    const pClr = ctx.confirmGhostBtn(ctx.t("reset"), () => ctx.clearOwnerPassword());
    pClr.disabled = !status.hasPassword;
    let savingPw = false;
    pIn.addEventListener("input", () => {
      pSave.disabled = savingPw || !pIn.value.trim();
    });
    const actions = ctx.el("div", "pass-actions");
    actions.appendChild(pSave);
    actions.appendChild(pClr);
    pRow.appendChild(pIn);
    pRow.appendChild(actions);
    fP.appendChild(pRow);
    fP.appendChild(ctx.el("p", "field-help", ctx.t("passHint")));
    pForm.appendChild(fP);
    pForm.addEventListener("submit", (ev) => {
      ev.preventDefault();
      const pw = pIn.value.trim();
      if (savingPw || !pw) return;
      savingPw = true;
      pSave.disabled = true;
      ctx
        .postJson("/api/local/config", { authPassword: pw })
        .then((res) => {
          const hasPw = Boolean(res && res.hasPassword);
          if (hasPw && window.BitLumenAuth && typeof window.BitLumenAuth.storeBrowserCredential === "function") {
            pIn.value = pw;
            window.BitLumenAuth.storeBrowserCredential(pForm);
          }
          savingPw = false;
          pIn.value = "";
          ctx.state.passwordSet = hasPw;
          if (ctx.state.status) ctx.state.status.hasPassword = hasPw;
          ctx.showToast(ctx.t("passUpdated"));
          ctx.render();
        })
        .catch((err) => {
          savingPw = false;
          pSave.disabled = !pIn.value.trim();
          ctx.showToast(String(err.message || err), true);
        });
    });
    accBody.appendChild(pForm);
    accSurf.appendChild(accBody);
    sAcc.appendChild(accSurf);
    panel.appendChild(sAcc);
  }

  function renderEngineSection(ctx, panel) {
    const status = ctx.state.status || {};
    const d = ctx.state.draft;
    const sEng = ctx.el("section", "section");
    const hEng = ctx.el("div", "sec-head");
    hEng.appendChild(ctx.el("span", "sec-label", ctx.t("secEngine")));
    hEng.appendChild(ctx.el("span", "sec-hint", ctx.t("secEngineHint")));
    sEng.appendChild(hEng);
    const engSurf = ctx.el("div", "surface");
    const engBody = ctx.el("div", "surface-block");
    const fC = ctx.el("div", "field");
    const cL = ctx.el("span", "field-label");
    const budgetMb = status.effectiveBudgetMb || 32;
    const usedMb = status.memUsedBytes ? Math.round(status.memUsedBytes / (1024 * 1024)) : 0;
    cL.appendChild(ctx.el("span", "", ctx.t("ramDynamicLabel")));
    cL.appendChild(ctx.el("span", "pill ok tnum", usedMb > 0 ? `${usedMb} / ${budgetMb} MiB` : `${budgetMb} MiB`));
    fC.appendChild(cL);
    fC.appendChild(ctx.el("span", "field-help", ctx.t("ramDynamicHelp")));
    engBody.appendChild(fC);
    engSurf.appendChild(engBody);

    const advDet = ctx.el("details", "disclosure");
    advDet.style.borderTop = "1px solid var(--line)";
    const advSum = ctx.el("summary");
    advSum.appendChild(ctx.el("span", "", ctx.t("engineAdvanced")));
    advSum.appendChild(ctx.el("span", "disclosure-summary-hint tnum", ctx.t("engineSummary")(d.dlLimit, d.ulLimit, d.connsLimit)));
    advDet.appendChild(advSum);
    const advBody = ctx.el("div", "disclosure-body surface-block");
    const advFields = ctx.el("div", "fields");
    [["dlLimit", "KB/s", ctx.t("dlLimit")], ["ulLimit", "KB/s", ctx.t("ulLimit")], ["connsLimit", "", ctx.t("connsLimit")]].forEach(([key, unit, lbl]) => {
      const f = ctx.el("label", "field");
      f.appendChild(ctx.el("span", "field-label", lbl));
      const bx = ctx.el("div", "input-box");
      const inp = ctx.el("input", "ctrl tnum");
      inp.type = "number";
      inp.value = String(d[key]);
      inp.addEventListener("input", () => { d[key] = Number(inp.value) || 0; ctx.state.dirty = true; });
      bx.appendChild(inp);
      if (unit) bx.appendChild(ctx.el("span", "input-unit", unit));
      f.appendChild(bx);
      advFields.appendChild(f);
    });
    advBody.appendChild(advFields);
    advDet.appendChild(advBody);
    engSurf.appendChild(advDet);

    const foot = ctx.el("div", "foot-actions");
    foot.appendChild(ctx.el("span", "sec-hint", ctx.state.dirty ? ctx.t("unsaved") : ctx.t("allSaved")));
    const save = ctx.el("button", "btn primary sm", ctx.t("saveChanges"));
    save.type = "button";
    save.addEventListener("click", () => submitDraft(ctx));
    foot.appendChild(save);
    engSurf.appendChild(foot);
    sEng.appendChild(engSurf);
    panel.appendChild(sEng);
  }

  function renderServerTab(ctx, panel) {
    renderNetworkSection(ctx, panel);
    renderAccessSection(ctx, panel);
    renderEngineSection(ctx, panel);
  }

  window.BitLumenServer = { renderServerTab, syncDraft, submitDraft };
})();
