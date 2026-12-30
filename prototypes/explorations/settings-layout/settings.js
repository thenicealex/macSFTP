(function () {
  const frame = document.querySelector("[data-window-frame]");
  const servers = document.querySelector("[data-servers]");
  let section = "general";
  let selectedServer = "production";
  let serversView = "list";
  let rules = [
    { pattern: "*.tar.gz", app: "Archive Utility" },
    { pattern: "*.json", app: "Visual Studio Code" },
    { pattern: "*.yml", app: "Visual Studio Code" },
    { pattern: "*.md", app: "Visual Studio Code" },
    { pattern: "*.png", app: "Preview" },
    { pattern: "*.log", app: "Console" },
  ];

  function patternSuffixLength(pattern) {
    const star = pattern.lastIndexOf("*");
    return star === -1 ? pattern.length : pattern.length - star - 1;
  }

  function sortRules() {
    rules = rules
      .map(function (rule, index) {
        return { rule: rule, index: index };
      })
      .sort(function (left, right) {
        const delta = patternSuffixLength(right.rule.pattern) - patternSuffixLength(left.rule.pattern);
        return delta !== 0 ? delta : left.index - right.index;
      })
      .map(function (entry) {
        return entry.rule;
      });
  }

  function renderRules() {
    const list = document.querySelector("[data-rule-list]");
    const empty = document.querySelector("[data-rule-empty]");
    if (!list || !empty) {
      return;
    }
    list.replaceChildren();
    rules.forEach(function (rule, index) {
      const row = document.createElement("div");
      row.className = "rule-row";

      const main = document.createElement("div");
      main.className = "rule-main";

      const pattern = document.createElement("span");
      pattern.className = "rule-pattern";
      pattern.title = rule.pattern;
      pattern.textContent = rule.pattern;

      const app = document.createElement("span");
      app.className = "rule-app";
      app.title = rule.app;
      app.textContent = rule.app;

      const remove = document.createElement("button");
      remove.className = "set-button";
      remove.type = "button";
      remove.textContent = "Remove";
      remove.setAttribute("aria-label", "Remove rule " + rule.pattern);
      remove.addEventListener("click", function () {
        rules.splice(index, 1);
        renderRules();
      });

      main.append(pattern, app);
      row.append(main, remove);
      list.append(row);
    });
    empty.hidden = rules.length !== 0;
  }

  function isCompact() {
    return frame.getAttribute("data-viewport") === "compact";
  }

  function renderSection() {
    document.querySelectorAll("[data-section]").forEach(function (button) {
      const active = button.getAttribute("data-section") === section;
      button.setAttribute("aria-current", active ? "page" : "false");
    });
    document.querySelectorAll("[data-panel]").forEach(function (panel) {
      panel.hidden = panel.getAttribute("data-panel") !== section;
    });
    renderServers();
  }

  function renderServers() {
    if (!servers) {
      return;
    }
    const view = isCompact() ? serversView : "split";
    servers.setAttribute("data-view", view);
    document.querySelectorAll("[data-server]").forEach(function (row) {
      row.setAttribute(
        "aria-current",
        row.getAttribute("data-server") === selectedServer ? "true" : "false"
      );
    });
    const title = document.querySelector("[data-server-title]");
    const nameField = document.querySelector("[data-server-name]");
    const hostField = document.querySelector("[data-server-host]");
    const userField = document.querySelector("[data-server-user]");
    const selected = document.querySelector('[data-server="' + selectedServer + '"]');
    if (title && selected) {
      title.textContent = "Edit Server";
      nameField.value = selected.getAttribute("data-name");
      hostField.value = selected.getAttribute("data-host");
      userField.value = selected.getAttribute("data-user");
    }
  }

  document.querySelectorAll("[data-section]").forEach(function (button) {
    button.addEventListener("click", function () {
      section = button.getAttribute("data-section");
      if (section === "servers") {
        serversView = "list";
      }
      renderSection();
    });
  });

  document.querySelectorAll("[data-server]").forEach(function (row) {
    row.addEventListener("click", function () {
      selectedServer = row.getAttribute("data-server");
      serversView = "editor";
      renderServers();
    });
  });

  const back = document.querySelector("[data-servers-back]");
  if (back) {
    back.addEventListener("click", function () {
      serversView = "list";
      renderServers();
    });
  }

  document.querySelectorAll(".switch, .theme-tile, .segment button").forEach(function (control) {
    control.addEventListener("click", function () {
      if (control.classList.contains("theme-tile") || control.parentElement.classList.contains("segment")) {
        const group = control.parentElement;
        group.querySelectorAll("button").forEach(function (button) {
          button.setAttribute("aria-pressed", String(button === control));
        });
        return;
      }
      const pressed = control.getAttribute("aria-pressed") === "true";
      control.setAttribute("aria-pressed", String(!pressed));
    });
  });

  const addRule = document.querySelector("[data-rule-add]");
  if (addRule) {
    addRule.addEventListener("click", function () {
      const patternInput = document.querySelector("[data-rule-pattern]");
      const appInput = document.querySelector("[data-rule-app]");
      const pattern = patternInput.value.trim();
      const app = appInput.value.trim();
      if (!pattern || !app) {
        return;
      }
      rules.push({ pattern: pattern, app: app });
      sortRules();
      patternInput.value = "";
      appInput.value = "";
      renderRules();
    });
  }

  const observer = new MutationObserver(function () {
    if (!isCompact()) {
      serversView = "list";
    }
    renderServers();
  });
  observer.observe(frame, { attributes: true, attributeFilter: ["data-viewport"] });

  sortRules();
  renderRules();
  renderSection();
})();
