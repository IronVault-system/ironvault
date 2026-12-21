"use strict";

(() => {
  const SCOPES = ["backup", "read", "admin"];

  const loginView = document.getElementById("login-view");
  const adminView = document.getElementById("admin-view");
  const loginForm = document.getElementById("login-form");
  const loginUser = document.getElementById("login-user");
  const loginPass = document.getElementById("login-pass");
  const loginError = document.getElementById("login-error");
  const signedInAs = document.getElementById("signed-in-as");
  const signOutButton = document.getElementById("sign-out");
  const banner = document.getElementById("banner");
  const loadError = document.getElementById("load-error");
  const configForm = document.getElementById("config-form");
  const configPath = document.getElementById("config-path");
  const serverListen = document.getElementById("server-listen");
  const serverRepository = document.getElementById("server-repository");
  const serverCertFile = document.getElementById("server-cert-file");
  const serverKeyFile = document.getElementById("server-key-file");
  const serverEncryptionKeyFile = document.getElementById("server-encryption-key-file");
  const serverClientCaFile = document.getElementById("server-client-ca-file");
  const serverRevoked = document.getElementById("server-revoked");
  const retentionDaily = document.getElementById("retention-daily");
  const retentionMonthly = document.getElementById("retention-monthly");
  const retentionYearly = document.getElementById("retention-yearly");
  const agentsContainer = document.getElementById("agents");
  const addAgentButton = document.getElementById("add-agent");
  const reloadButton = document.getElementById("reload-config");
  const saveButton = document.getElementById("save-config");

  let authHeader = null;
  let view = null;
  let working = null;

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function field(labelText, control, hintText, authKind) {
    const label = el("label", "field");
    label.append(el("span", "field-label", labelText));
    label.append(control);
    if (hintText) label.append(el("span", "hint", hintText));
    if (authKind) label.dataset.auth = authKind;
    return label;
  }

  function textInput(value, placeholder, type) {
    const input = document.createElement("input");
    input.type = type || "text";
    input.value = value || "";
    if (placeholder) input.placeholder = placeholder;
    input.spellcheck = false;
    return input;
  }

  function setBanner(message, kind) {
    banner.textContent = message || "";
    banner.className = "banner " + (kind || "success");
    banner.hidden = !message;
  }

  function setLoginError(message) {
    loginError.textContent = message || "";
    loginError.hidden = !message;
  }

  function setLoadError(message) {
    loadError.textContent = message || "";
    loadError.hidden = !message;
  }

  function basicAuthHeader(login, password) {
    const bytes = new TextEncoder().encode(login + ":" + password);
    let binary = "";
    for (const byte of bytes) binary += String.fromCharCode(byte);
    return "Basic " + btoa(binary);
  }

  async function api(path, options) {
    const opts = options || {};
    const headers = { Accept: "application/json" };
    if (opts.headers) Object.assign(headers, opts.headers);
    if (authHeader) headers.Authorization = authHeader;
    if (opts.body !== undefined) headers["Content-Type"] = "application/json";
    const response = await fetch(path, {
      method: opts.method || "GET",
      headers,
      body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
      cache: "no-store",
      credentials: "omit",
    });
    const text = await response.text();
    let data = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch (parseError) {
        data = { error: text };
      }
    }
    if (!response.ok) {
      const message = (data && (data.error || data.message)) || ("Request failed with HTTP " + response.status);
      const error = new Error(message);
      error.status = response.status;
      throw error;
    }
    return data;
  }

  function makeWorking(config) {
    const server = config.server || {};
    const retention = config.retention || {};
    return {
      config_version: config.config_version,
      server: {
        listen: server.listen || "",
        cert_file: server.cert_file || "",
        key_file: server.key_file || "",
        repository: server.repository || "",
        encryption_key_file: server.encryption_key_file || "",
        client_ca_file: server.client_ca_file || "",
        revoked_client_cert_sha256: Array.isArray(server.revoked_client_cert_sha256)
          ? server.revoked_client_cert_sha256.slice()
          : [],
      },
      retention: {
        daily_days: retention.daily_days,
        monthly_months: retention.monthly_months,
        yearly_years: retention.yearly_years,
      },
      agents: (Array.isArray(config.agents) ? config.agents : []).map((agent) => ({
        id: agent.id || "",
        agent_id: agent.agent_id || "",
        auth_type: agent.auth_type === "login" ? "login" : "token",
        login: agent.login || "",
        token: "",
        password: "",
        token_configured: Boolean(agent.token_configured),
        password_configured: Boolean(agent.password_configured),
        scopes: Array.isArray(agent.scopes) ? agent.scopes.slice() : [],
        existing: true,
      })),
    };
  }

  function renderConfig() {
    configPath.textContent = view.config_path || "in-memory configuration (start the server with --config to save)";
    serverListen.value = working.server.listen;
    serverRepository.value = working.server.repository;
    serverCertFile.value = working.server.cert_file;
    serverKeyFile.value = working.server.key_file;
    serverEncryptionKeyFile.value = working.server.encryption_key_file;
    serverClientCaFile.value = working.server.client_ca_file;
    serverRevoked.value = working.server.revoked_client_cert_sha256.join("\n");
    retentionDaily.value = String(working.retention.daily_days ?? "");
    retentionMonthly.value = String(working.retention.monthly_months ?? "");
    retentionYearly.value = String(working.retention.yearly_years ?? "");
    renderAgents();
  }

  function updateAuthVisibility(row, authType) {
    row.querySelectorAll("[data-auth]").forEach((node) => {
      node.classList.toggle("auth-hidden", node.dataset.auth !== authType);
    });
  }

  function renderAgents() {
    agentsContainer.replaceChildren();
    working.agents.forEach((agent, index) => {
      const row = el("fieldset", "agent");
      const head = el("div", "agent-head");
      const title = el("div");
      title.append(el("span", "agent-title", agent.id.trim() || "New credential"));
      if (agent.scopes.includes("admin")) {
        title.append(el("span", "badge admin", "admin"));
      }
      if (!agent.existing) {
        title.append(el("span", "badge new", "new"));
      }
      const removeButton = el("button", "danger", "Remove");
      removeButton.type = "button";
      removeButton.addEventListener("click", () => {
        working.agents.splice(index, 1);
        renderAgents();
      });
      head.append(title, removeButton);
      row.append(head);

      const grid = el("div", "grid two");

      const idInput = textInput(agent.id, "credential-id");
      idInput.addEventListener("input", (event) => {
        agent.id = event.target.value;
      });
      grid.append(field("ID", idInput, "Unique credential id (letters, digits, - _ .)."));

      const agentIdInput = textInput(agent.agent_id, "defaults to ID");
      agentIdInput.addEventListener("input", (event) => {
        agent.agent_id = event.target.value;
      });
      grid.append(field("Backup agent ID (optional)", agentIdInput, "Map a read-only recovery credential to the backup identity."));

      const authSelect = document.createElement("select");
      [["token", "Token (bearer)"], ["login", "Login + password"]].forEach(([value, label]) => {
        const option = document.createElement("option");
        option.value = value;
        option.textContent = label;
        authSelect.append(option);
      });
      authSelect.value = agent.auth_type;
      authSelect.addEventListener("change", (event) => {
        agent.auth_type = event.target.value;
        updateAuthVisibility(row, agent.auth_type);
      });
      grid.append(field("Authentication", authSelect));
      row.append(grid);

      const secretGrid = el("div", "grid two");

      const tokenInput = textInput("", agent.token_configured ? "Leave blank to keep existing token hash" : "Enter a new token", "password");
      tokenInput.autocomplete = "new-password";
      tokenInput.addEventListener("input", (event) => {
        agent.token = event.target.value;
      });
      const tokenField = field(
        "New token",
        tokenInput,
        agent.token_configured ? "A token hash is configured; leave blank to preserve it." : "Required for a new token credential.",
        "token"
      );
      secretGrid.append(tokenField);

      const loginInput = textInput(agent.login, "login name");
      loginInput.autocomplete = "off";
      loginInput.addEventListener("input", (event) => {
        agent.login = event.target.value;
      });
      const loginField = field("Login", loginInput, "HTTP Basic login for this credential.", "login");
      secretGrid.append(loginField);

      const passwordInput = textInput("", agent.password_configured ? "Leave blank to keep existing password hash" : "Enter a new password", "password");
      passwordInput.autocomplete = "new-password";
      passwordInput.addEventListener("input", (event) => {
        agent.password = event.target.value;
      });
      const passwordField = field(
        "New password",
        passwordInput,
        agent.password_configured ? "A password hash is configured; leave blank to preserve it." : "Required for a new login credential.",
        "login"
      );
      secretGrid.append(passwordField);
      row.append(secretGrid);

      row.append(el("span", "field-label", "Scopes"));
      const scopesWrap = el("div", "scopes");
      const scopeBoxes = {};
      SCOPES.forEach((scope) => {
        const label = el("label", "scope");
        const checkbox = document.createElement("input");
        checkbox.type = "checkbox";
        checkbox.checked = agent.scopes.includes(scope);
        checkbox.addEventListener("change", () => {
          agent.scopes = SCOPES.filter((name) => scopeBoxes[name].checked);
        });
        scopeBoxes[scope] = checkbox;
        label.append(checkbox, el("span", "", scope === "admin" ? "admin (configuration UI)" : scope));
        scopesWrap.append(label);
      });
      row.append(scopesWrap);

      updateAuthVisibility(row, agent.auth_type);
      agentsContainer.append(row);
    });
  }

  function collectUpdate() {
    const required = [
      [serverListen, "Listen address"],
      [serverCertFile, "TLS certificate file"],
      [serverKeyFile, "TLS private key file"],
      [serverRepository, "Repository directory"],
    ];
    for (const [input, label] of required) {
      if (!input.value.trim()) throw new Error(label + " is required.");
    }
    const parseCount = (input, label) => {
      const value = Number(input.value);
      if (!Number.isInteger(value) || value < 0) {
        throw new Error(label + " must be a non-negative whole number.");
      }
      return value;
    };
    const revoked = serverRevoked.value
      .split(/[\s,]+/)
      .map((value) => value.trim())
      .filter((value) => value.length > 0);
    return {
      config_version: working.config_version,
      server: {
        listen: serverListen.value.trim(),
        cert_file: serverCertFile.value.trim(),
        key_file: serverKeyFile.value.trim(),
        repository: serverRepository.value.trim(),
        encryption_key_file: serverEncryptionKeyFile.value.trim() || null,
        client_ca_file: serverClientCaFile.value.trim() || null,
        revoked_client_cert_sha256: revoked,
      },
      retention: {
        daily_days: parseCount(retentionDaily, "Daily window"),
        monthly_months: parseCount(retentionMonthly, "Monthly pins"),
        yearly_years: parseCount(retentionYearly, "Yearly pins"),
      },
      agents: working.agents.map((agent) => {
        const update = {
          id: agent.id.trim(),
          agent_id: agent.agent_id.trim() || null,
          auth_type: agent.auth_type,
          scopes: SCOPES.filter((scope) => agent.scopes.includes(scope)),
        };
        if (agent.auth_type === "login") {
          update.login = agent.login.trim();
          if (agent.password !== "") update.password = agent.password;
        } else if (agent.token.trim() !== "") {
          update.token = agent.token.trim();
        }
        return update;
      }),
    };
  }

  function signOut(message) {
    authHeader = null;
    view = null;
    working = null;
    agentsContainer.replaceChildren();
    setBanner("", "success");
    setLoadError("");
    adminView.hidden = true;
    loginView.hidden = false;
    loginPass.value = "";
    if (message) setLoginError(message);
    if (loginUser.value) loginPass.focus();
  }

  async function loadConfig(successMessage) {
    setLoadError("");
    try {
      const data = await api("/api/v1/admin/config");
      view = data;
      working = makeWorking(data);
      renderConfig();
      if (successMessage) setBanner(successMessage, "success");
    } catch (error) {
      if (error.status === 401 || error.status === 403) {
        signOut("Your session is no longer authorized. Sign in again.");
      } else {
        setLoadError(error.message || "Unable to load configuration.");
      }
    }
  }

  loginForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    setLoginError("");
    const login = loginUser.value.trim();
    const password = loginPass.value;
    if (!login || !password) {
      setLoginError("Enter both login and password.");
      return;
    }
    authHeader = basicAuthHeader(login, password);
    try {
      const data = await api("/api/v1/admin/config");
      view = data;
      working = makeWorking(data);
      signedInAs.textContent = "Signed in as " + login;
      loginPass.value = "";
      loginView.hidden = true;
      adminView.hidden = false;
      setBanner("", "success");
      setLoginError("");
      renderConfig();
    } catch (error) {
      authHeader = null;
      if (error.status === 401) setLoginError("Invalid login or password.");
      else if (error.status === 403) setLoginError("This account does not have the admin scope.");
      else setLoginError(error.message || "Unable to load configuration.");
    }
  });

  signOutButton.addEventListener("click", () => signOut(""));

  reloadButton.addEventListener("click", async () => {
    if (!authHeader) return;
    reloadButton.disabled = true;
    setBanner("", "success");
    try {
      await loadConfig("Loaded the current configuration from the server.");
    } finally {
      reloadButton.disabled = false;
    }
  });

  addAgentButton.addEventListener("click", () => {
    if (!working) return;
    working.agents.push({
      id: "",
      agent_id: "",
      auth_type: "token",
      login: "",
      token: "",
      password: "",
      token_configured: false,
      password_configured: false,
      scopes: ["backup", "read"],
      existing: false,
    });
    renderAgents();
    const rows = agentsContainer.querySelectorAll(".agent");
    const lastRow = rows[rows.length - 1];
    if (lastRow) {
      const firstInput = lastRow.querySelector("input");
      if (firstInput) firstInput.focus();
    }
  });

  configForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!authHeader) return;
    setBanner("", "success");
    let update;
    try {
      update = collectUpdate();
    } catch (error) {
      setBanner(error.message, "error");
      return;
    }
    saveButton.disabled = true;
    try {
      const response = await api("/api/v1/admin/config", { method: "PUT", body: update });
      view = response.config;
      working = makeWorking(response.config);
      renderConfig();
      setBanner(response.message || "Configuration saved. Restart the server to apply changes.", "success");
    } catch (error) {
      if (error.status === 401 || error.status === 403) {
        signOut("Your session is no longer authorized. Sign in again.");
      } else {
        setBanner(error.message || "Unable to save configuration.", "error");
      }
    } finally {
      saveButton.disabled = false;
    }
  });

  loginUser.focus();
})();
