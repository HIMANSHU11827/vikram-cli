(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = {
    approvals: null,
    questions: null,
    loading: false,
    error: "",
    actionError: "",
    busyApproval: "",
    busyQuestion: ""
  };

  function isActive(vk) {
    return vk.state.view === "inbox";
  }

  function previewText(preview) {
    return K.approvalPreviewText ? K.approvalPreviewText(preview) : "";
  }

  async function load(vk, force) {
    if (S.loading) return;
    S.loading = true;
    if (force) S.error = "";
    if (isActive(vk)) vk.refreshView();
    const errors = [];
    let approvals = null;
    let questions = null;
    try {
      const list = await vk.invoke("list_approvals");
      approvals = Array.isArray(list) ? list : [];
    } catch (e) {
      errors.push("Approvals: " + vk.errorText(e));
    }
    try {
      const list = await vk.invoke("list_questions");
      questions = Array.isArray(list) ? list : [];
    } catch (e) {
      errors.push("Questions: " + vk.errorText(e));
    }
    if (approvals !== null) S.approvals = approvals;
    if (questions !== null) S.questions = questions;
    S.error = errors.join(" · ");
    if (errors.length) vk.showError("Inbox unavailable", S.error);
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function actionButton(label, opts) {
    const btn = K.makeNode("button", "mini-btn" + (opts && opts.primary ? " is-primary" : "") + (opts && opts.danger ? " is-danger" : ""));
    btn.type = "button";
    btn.textContent = label;
    if (opts && opts.disabled) btn.disabled = true;
    if (opts && opts.title) btn.title = opts.title;
    if (opts && opts.onClick) btn.addEventListener("click", opts.onClick);
    return btn;
  }

  async function answerApproval(vk, approval, allow, persist) {
    if (!approval || S.busyApproval) return;
    S.busyApproval = approval;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("answer_approval", { approval: approval, allow: !!allow, persist: !!persist });
      if (typeof vk.forgetApproval === "function") vk.forgetApproval(approval);
      S.busyApproval = "";
      await load(vk, true);
      K.toast(allow ? (persist ? "Always allowed" : "Allowed once") : "Denied", { kind: "ok" });
    } catch (e) {
      S.busyApproval = "";
      S.actionError = vk.errorText(e);
      vk.showError("Approval failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function answerQuestion(vk, requestId, answer) {
    if (!requestId || S.busyQuestion) return;
    const text = String(answer === null || answer === undefined ? "" : answer).trim();
    if (!text) return;
    S.busyQuestion = requestId;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("answer_question", { requestId: requestId, answer: text });
      if (typeof vk.forgetQuestion === "function") vk.forgetQuestion(requestId);
      S.busyQuestion = "";
      await load(vk, true);
      K.toast("Answer sent", { kind: "ok" });
    } catch (e) {
      S.busyQuestion = "";
      S.actionError = vk.errorText(e);
      vk.showError("Answer failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function dismissQuestion(vk, requestId) {
    if (!requestId || S.busyQuestion) return;
    S.busyQuestion = requestId;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("dismiss_question", { requestId: requestId });
      if (typeof vk.forgetQuestion === "function") vk.forgetQuestion(requestId);
      S.busyQuestion = "";
      await load(vk, true);
    } catch (e) {
      S.busyQuestion = "";
      S.actionError = vk.errorText(e);
      vk.showError("Dismiss failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  function buildApprovalCard(vk, raw) {
    const approvalId = raw.approval === undefined || raw.approval === null ? "" : String(raw.approval);
    const verb = raw.verb === undefined || raw.verb === null ? "" : String(raw.verb);
    const resource = raw.resource === undefined || raw.resource === null ? "" : String(raw.resource);
    const reason = raw.reason === undefined || raw.reason === null ? "" : String(raw.reason);
    const amendment = raw.amendment === undefined || raw.amendment === null ? "" : String(raw.amendment);
    const busy = S.busyApproval === approvalId;
    const card = K.makeNode("div", "approval-card");
    const head = K.makeNode("div", "approval-head");
    head.appendChild(K.makeNode("span", "approval-title", "Allow " + (verb || "this action") + "?"));
    card.appendChild(head);
    if (resource) {
      const res = K.makeNode("div", "approval-resource-full", resource);
      res.title = resource;
      card.appendChild(res);
    }
    if (reason) card.appendChild(K.makeNode("div", "approval-reason", reason));
    if (amendment) card.appendChild(K.makeNode("div", "approval-amendment", "Amendment: " + amendment));
    const preview = previewText(raw.preview);
    if (preview) {
      const block = K.makeNode("pre", "preview-block", K.capText ? K.capText(preview, 6000) : preview);
      card.appendChild(block);
    }
    const actions = K.makeNode("div", "row-actions");
    actions.appendChild(actionButton("Allow once", {
      primary: true,
      disabled: busy,
      onClick: function () { answerApproval(vk, approvalId, true, false); }
    }));
    if (amendment) {
      actions.appendChild(actionButton("Always allow", {
        disabled: busy,
        onClick: function () { answerApproval(vk, approvalId, true, true); }
      }));
    }
    actions.appendChild(actionButton("Deny", {
      danger: true,
      disabled: busy,
      onClick: function () { answerApproval(vk, approvalId, false, false); }
    }));
    card.appendChild(actions);
    return card;
  }

  function buildQuestionCard(vk, raw) {
    const requestId = raw.requestId === undefined || raw.requestId === null
      ? (raw.request_id === undefined || raw.request_id === null ? "" : String(raw.request_id))
      : String(raw.requestId);
    const question = raw.question === undefined || raw.question === null ? "" : String(raw.question);
    const choices = Array.isArray(raw.choices) ? raw.choices.map(String) : [];
    const busy = S.busyQuestion === requestId;
    const card = K.makeNode("div", "question-card");
    const head = K.makeNode("div", "approval-head");
    head.appendChild(K.makeNode("span", "approval-title", "Question"));
    card.appendChild(head);
    card.appendChild(K.makeNode("div", "question-text", question));
    if (choices.length) {
      const choiceWrap = K.makeNode("div", "question-choices");
      choices.forEach(function (choice) {
        choiceWrap.appendChild(actionButton(choice, {
          disabled: busy,
          onClick: function () { answerQuestion(vk, requestId, choice); }
        }));
      });
      card.appendChild(choiceWrap);
    }
    const row = K.makeNode("div", "question-answer-row");
    const input = document.createElement("input");
    input.className = "ui-input";
    input.type = "text";
    input.placeholder = "Type an answer";
    input.autocomplete = "off";
    input.spellcheck = false;
    const submit = function () {
      const value = String(input.value || "").trim();
      if (!value) {
        input.focus();
        return;
      }
      answerQuestion(vk, requestId, value);
    };
    input.addEventListener("keydown", function (event) {
      if (event.key === "Enter") {
        event.preventDefault();
        submit();
      }
    });
    row.appendChild(input);
    row.appendChild(actionButton("Answer", {
      primary: true,
      disabled: busy,
      onClick: submit
    }));
    row.appendChild(actionButton("Dismiss", {
      disabled: busy,
      onClick: function () { dismissQuestion(vk, requestId); }
    }));
    card.appendChild(row);
    return card;
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.approvals === null && S.questions === null && !S.error) {
      root.appendChild(K.loadingState("Loading inbox…"));
      return root;
    }
    if (S.error && S.approvals === null && S.questions === null) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk, true); } }));
      return root;
    }
    if (S.error) root.appendChild(K.banner("warn", "Some inbox data could not be loaded", S.error));
    if (S.actionError) root.appendChild(K.banner("warn", "Action failed", S.actionError));
    const approvals = S.approvals || [];
    const questions = S.questions || [];
    if (!approvals.length && !questions.length) {
      root.appendChild(K.emptyState("inbox", "Nothing is waiting for you.", "Approvals and questions from running sessions will appear here."));
      return root;
    }
    if (approvals.length) {
      root.appendChild(K.makeNode("h2", "view-section-title", "Approvals (" + approvals.length + ")"));
      approvals.forEach(function (raw) {
        root.appendChild(buildApprovalCard(vk, raw || {}));
      });
    }
    if (questions.length) {
      root.appendChild(K.makeNode("h2", "view-section-title", "Questions (" + questions.length + ")"));
      questions.forEach(function (raw) {
        root.appendChild(buildQuestionCard(vk, raw || {}));
      });
    }
    return root;
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
  }

  window.VK_MODULES.inbox = {
    icon: "inbox",
    title: "Inbox",
    sub: "Approvals and questions waiting for your decision.",
    actions: actions,
    build: build,
    refresh: function (vk) { load(vk, true); },
    enter: function (vk) { load(vk, false); }
  };
})();
