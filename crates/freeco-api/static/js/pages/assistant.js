// FreEco.ai — Freeco Assistant: a global concierge widget present on every page.
// It listens (chat + voice), guides setup, and routes the user to the right
// builder (agents, teams, workflows, tools/MCP, channels, local AI). It talks to
// a concierge agent over the normal message API; if none exists yet it offers to
// create one. This is the v1 shell for the self-running company/nonprofit
// concierge — deeper autonomous orchestration builds on top of it.
'use strict';

function freecoAssistant() {
  var mId = 0;
  return {
    open: false,
    booted: false,
    agent: null,          // resolved concierge agent
    noAgents: false,      // true when the workspace has no agents yet
    input: '',
    sending: false,
    // True from the moment Enter is pressed until `sending` takes over, so the
    // awaited work in between cannot be started twice.
    _starting: false,
    messages: [],         // { id, role: 'user'|'freeco'|'system', html, ts }
    // voice
    recording: false,
    recordingTime: 0,
    _rec: null,
    _chunks: [],
    _timer: null,
    // spoken replies (browser text-to-speech, offline, in a warm male voice)
    voiceOut: (function() { try { return localStorage.getItem('freeco-voice-out') !== 'off'; } catch (e) { return true; } })(),
    speaking: false,
    paused: false,
    _voice: null,
    // window state — resizable, movable, full-screen
    fullscreen: false,
    // Restored alongside pos: without this the panel remembers coordinates but
    // snaps back to the docked corner, which looks like the position was lost.
    moved: (function () {
      try { return localStorage.getItem('freeco-widget-moved') === '1'; } catch (e) { return false; }
    })(),
    // Position and size survive reloads. A widget that forgets where you put
    // it has to be dragged back every single session, which is why people stop
    // moving it at all and just tolerate it sitting in the wrong place.
    pos: (function () {
      try {
        var v = JSON.parse(localStorage.getItem('freeco-widget-pos') || 'null');
        if (v && typeof v.x === 'number' && typeof v.y === 'number') return v;
      } catch (e) { /* private mode, or someone edited it by hand */ }
      return { x: 0, y: 0 };
    })(),
    size: (function () {
      try {
        var v = JSON.parse(localStorage.getItem('freeco-widget-size') || 'null');
        if (v && v.w >= 300 && v.h >= 320) return v;
      } catch (e) { /* fall through to the default */ }
      return { w: 380, h: 560 };
    })(),
    _drag: null,
    _resize: null,
    // attachments queued for the next message
    showAttach: false,
    attachments: [],       // { name, kind } uploaded and ready to send
    attaching: false,
    // live progress — what Freeco is doing right now, so a misheard request can
    // be caught and stopped instead of running to completion in silence
    steps: [],             // { text, kind: 'phase'|'tool'|'note' }
    showSteps: false,     // opens while the agent works, collapses when it is done
    awaitingConfirm: false,  // voice transcript is in the box, waiting for review
    // The popup's own conversation on the server, and whose it is: the CEO's,
    // or another agent's opened from history. Kept across reloads.
    sessionId: null,
    sessionAgentId: null,
    approvals: [],           // permission requests, answered inline in this chat

    // Quick-setup topics — each routes to the relevant builder and seeds a
    // guiding prompt so Freeco can walk the user through it.
    topics: [
      { id: 'company',  label: 'Set up a company / nonprofit', page: 'workflows', icon: 'M3 21h18M5 21V7l7-4 7 4v14M9 9h1M9 13h1M9 17h1M14 9h1M14 13h1M14 17h1',
        seed: 'Help me set up a self-running company. Walk me through idea, structure, and which agent teams I need (planning, email, site, sales, production, development, accounting).' },
      { id: 'team',     label: 'Add an agent or team', page: 'agents', icon: 'M17 21v-2a4 4 0 0 0-4-4H5a4 4 0 0 0-4 4v2M9 7a4 4 0 1 0 0 .01M23 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75',
        seed: 'What agents or teams should I create first, and how do I set each one up?' },
      { id: 'workflow', label: 'Create a workflow', page: 'workflows', icon: 'M6 3v12M6 21a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM6 9a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM18 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM18 9c0 4-6 4-6 8',
        seed: 'Help me design a workflow that connects my agents and runs a repeatable task end to end.' },
      { id: 'tools',    label: 'Connect a tool / MCP', page: 'skills', icon: 'M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z',
        seed: 'What tools and MCP servers do I need for this, and how do I install and connect them?' },
      { id: 'services', label: 'Connect a CRM, voice, or accounting app', page: 'settings', settingsTab: 'services', icon: 'M20 7h-9M14 17H5M17 3a4 4 0 1 0 0 8 4 4 0 0 0 0-8zM7 13a4 4 0 1 0 0 8 4 4 0 0 0 0-8z',
        seed: 'Help me set up the services my company needs — a CRM for contacts/donors, real-time voice calling, or accounting. Which should I install first (local via Docker, recommended, or web), and walk me through it. If a CRM is best, propose Twenty for local and offer to install and connect it.' },
      { id: 'channel',  label: 'Connect email / site / channel', page: 'channels', icon: 'M4 4h16v16H4zM22 6l-10 7L2 6',
        seed: 'Help me connect a channel — email, a website, or a domain — so my agents can act in the real world.' },
      { id: 'localai',  label: 'Set up free local AI', page: 'settings', icon: 'M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zM2 12h20',
        seed: 'Set up free local AI (Gemma 4, running on this device) so I can work privately with no cloud cost.' }
    ],

    init: function() {
      var self = this;
      // The unsent draft survives closing the popup, changing page or a
      // reload; it was lost with the component.
      try { if (!this.input) this.input = localStorage.getItem('freeco-draft:popup') || ''; } catch (e) { /* no storage */ }
      this.$watch('input', function(val) {
        try {
          if (val && val.trim()) localStorage.setItem('freeco-draft:popup', val);
          else localStorage.removeItem('freeco-draft:popup');
        } catch (e) { /* no storage */ }
      });
      // The working log follows the work: open while the agent is running, so
      // the current step is visible, and collapsed once it is done, so a
      // finished task leaves the conversation rather than its tool output on
      // screen. It was open permanently, and every task's steps stayed
      // between the user and the previous message. Still toggleable by hand.
      this.$watch('sending', function(busy) { self.showSteps = !!busy; });
      // Re-resolve the concierge agent whenever the shared agent list changes.
      // The local guess keeps the widget usable before the server answers; the
      // server's answer then replaces it, and is the one that decides.
      this.$watch('$store.app.agents', function() {
        if (!self._agentFromServer) self._resolveAgent();
      });
      this._resolveAgent();
      this._resolveAgentFromServer().then(function(ok) {
        self._agentFromServer = ok;
        self._restoreConversation();
      });
      // Launcher and STOP were fixed to their corners and could not be moved.
      this.initDraggableWidgets();
      // A widget parked off the edge of a resized window becomes unreachable,
      // so pull both back inside whenever the viewport shrinks.
      window.addEventListener('resize', function () {
        ['.freeco-dock', '.freeco-estop'].forEach(function (sel) {
          var el = document.querySelector(sel);
          if (el && el.style.left) self._placeWidget(el, parseFloat(el.style.left), parseFloat(el.style.top));
        });
      });
      // Surface permission requests in this chat, where the user already is.
      this.loadApprovals();
      setInterval(function() { self.loadApprovals(); }, 5000);
      // The model list was only fetched by a toggle that nothing rendered, so
      // it was always empty. The picker in the input row needs it up front.
      this.loadModels();
      // Browsers load TTS voices asynchronously — grab them now and again when
      // the list becomes available, so the first spoken reply already has a
      // good male voice picked.
      if (window.speechSynthesis) {
        self._voice = self._pickVoice();
        window.speechSynthesis.onvoiceschanged = function() { self._voice = self._pickVoice(); };
      }
      this.booted = true;
    },

    // Ask the server which agent is the assistant.
    //
    // This is a question about roles, and the browser only has names to go on.
    // Guessing from names is what sent this chat to the shopping agent, so the
    // answer now comes from /api/assistant and the local guess below is only a
    // fallback for when that call cannot be made at all.
    _resolveAgentFromServer: async function() {
      try {
        var res = await FreecoAPI.get('/api/assistant');
        if (res && res.id) {
          this.agent = { id: res.id, name: res.name };
          this.noAgents = false;
          return true;
        }
      } catch (e) { /* fall through to the local guess */ }
      return false;
    },

    _resolveAgent: function() {
      var agents = (window.Alpine && Alpine.store('app') && Alpine.store('app').agents) || [];
      if (!agents.length) { this.agent = null; this.noAgents = true; return; }
      this.noAgents = false;
      // Prefer an agent that is clearly the concierge; else fall back to the first.
      //
      // "freeco" is NOT a signal: it is the product name, so `freeco-shopping`,
      // `freeco-collector` and every other bundled agent contain it. Matching on
      // it sent the concierge's chat to whichever such agent happened to sort
      // first -- shopping, in a list where it preceded the assistant -- so
      // messages typed to Freeco were answered by the shopping agent.
      //
      // Ranked rather than first-match, because `find` returns whatever comes
      // first in registry order and the concierge is not reliably first.
      var rank = function(a) {
        var n = (a.name || '').toLowerCase();
        if (n === 'freeco.ai assistant') return 3;
        if (n.indexOf('concierge') !== -1) return 2;
        if (n.indexOf('assistant') !== -1) return 1;
        return 0;
      };
      var best = null, bestRank = 0;
      agents.forEach(function(a) {
        var r = rank(a);
        if (r > bestRank) { bestRank = r; best = a; }
      });
      this.agent = best || agents[0];
    },

    // Freeco should work the moment you open it. If the workspace has no
    // agents, create the bundled concierge automatically instead of telling the
    // user to go build one — nobody should have to assemble their assistant
    // before they can ask it anything.
    _ensureConcierge: async function() {
      if (this.agent || this._creatingAgent) return;
      this._creatingAgent = true;
      try {
        var res = await FreecoAPI.post('/api/agents', { template: 'freeco-concierge' });
        if (res && (res.agent_id || res.name)) {
          try { await Alpine.store('app').refreshAgents(); } catch (e) { /* optional */ }
          this._resolveAgent();
          if (!this.agent && res.name) {
            this.agent = { id: res.agent_id, name: res.name };
            this.noAgents = false;
          }
        }
      } catch (e) {
        // Leave noAgents true; send() will show the manual path.
      }
      this._creatingAgent = false;
    },

    toggle: function() {
      this.open = !this.open;
      if (this.open) {
        this._resolveAgent();
        if (!this.agent) this._ensureConcierge();
        if (!this.messages.length) this._greet();
        var self = this;
        this.$nextTick(function() {
          var el = document.getElementById('freeco-input');
          if (el) el.focus();
          self._scroll();
        });
      }
    },

    _greet: function() {
      var name = (window.Alpine && Alpine.store('app') && Alpine.store('app').sessionUser) || '';
      var hi = name ? ('Hi ' + name + ' — ') : 'Hi — ';
      this.messages.push({
        id: ++mId, role: 'freeco', ts: Date.now(),
        html: '<p>' + hi + "I'm <strong>Freeco</strong>, your Ethical Executive AI Assistant &amp; Concierge. Tell me what you want to build — a company, a nonprofit, a workflow, or just shop and chat — and I'll help you set up the agents, tools and channels to run it. Pick a shortcut below or just type/talk.</p>"
      });
    },

    // Quick-setup: jump to the relevant builder and hand Freeco a guiding prompt.
    quick: function(topic) {
      // Some destinations are a Settings sub-tab (e.g. Services). Stash the tab
      // so the Settings page opens straight to it.
      if (topic.settingsTab) { try { window.__freecoSettingsTab = topic.settingsTab; } catch (e) { /* ignore */ } }
      window.dispatchEvent(new CustomEvent('freeco-navigate', { detail: topic.page }));
      this.input = topic.seed;
      if (this.agent) { this.send(); }
      else {
        this.messages.push({ id: ++mId, role: 'freeco', ts: Date.now(),
          html: '<p>I’ve opened the <strong>' + topic.page + '</strong> page for you. Create your first agent there and I’ll guide the rest.</p>' });
        this._scroll();
      }
    },

    // Told once per session, not per utterance. A warning that fires on every
    // sentence gets dismissed reflexively and stops being a warning.
    _cloudDictationWarned: false,
    sttOnDevice: null,

    _warnCloudDictation: function () {
      if (this._cloudDictationWarned) return;
      this._cloudDictationWarned = true;
      this.messages.push({
        id: ++mId, role: 'system', ts: Date.now(),
        html: 'Dictation is running <strong>through your browser vendor\u2019s servers</strong>, ' +
              'not on this device \u2014 on-device speech recognition is unavailable here. ' +
              'Your recorded voice leaves this machine and its retention is not documented. ' +
              'For anything confidential, type it, or run a local Whisper server and set ' +
              '<code>[media].audio_base_url</code> to it.'
      });
      this._scroll();
    },

    // ---- Model picker -------------------------------------------------
    // Switching model mid-conversation matters because tasks are not uniform:
    // a cheap fast model handles most turns, and only some need the expensive
    // one. Without this the choice is buried in agent settings, so nobody
    // makes it and every message costs whatever the default costs.

    showModels: false,
    models: [],
    currentModel: '',
    currentProvider: '',

    // Only models that can actually answer here, labelled with who serves them
    // and what they cost.
    //
    // This read `/api/models/catalog`, which lists every model the product
    // knows of whether or not a key is configured, and showed a bare id. Two
    // things follow from that, and both have already cost real time: a model
    // whose provider has no key is offered and fails at send, and a model that
    // does not support tools is offered to an agent that always sends tools,
    // which fails with "No endpoints found that support tool use". Neither is
    // recoverable by the user from a list of bare names.
    //
    // `/api/models` carries `available` (the provider is configured) and
    // `supports_tools`, so both are filtered here rather than discovered on the
    // first message.
    async loadModels() {
      try {
        // The assistant's own model, not the system default.
        //
        // This read `status.default_model`, which is the model new agents are
        // created with -- so the widget showed one model while the assistant
        // it talks to was running another, and the same assistant appeared to
        // be two different agents depending on which surface you looked at.
        // The agent is the authority on what the agent is using.
        var agentId = this.agent && this.agent.id;
        var agent = agentId
          ? await FreecoAPI.get('/api/agents/' + encodeURIComponent(agentId)).catch(function () { return null; })
          : null;
        if (agent && agent.model_name) {
          this.currentModel = agent.model_name;
          this.currentProvider = agent.model_provider || '';
        } else {
          var status = await FreecoAPI.get('/api/status').catch(function () { return {}; });
          this.currentModel = (status && status.default_model) || this.currentModel || '';
        }
        var data = await FreecoAPI.get('/api/models').catch(function () { return null; });
        var list = (data && (data.models || data)) || [];
        if (!Array.isArray(list)) list = [];

        this.models = list.filter(function (m) {
          // `supports_tools` missing means unknown, not false: an older
          // catalogue entry should not be hidden on a field it never had.
          return m && m.id && m.available !== false && m.supports_tools !== false;
        }).map(function (m) {
          var inC = Number(m.input_cost_per_m || 0), outC = Number(m.output_cost_per_m || 0);
          var price = (!inC && !outC) ? 'free'
            : '$' + inC + '/$' + outC + ' per M';
          var name = m.display_name || m.id;
          return {
            id: m.id,
            provider: m.provider || '',
            free: (!inC && !outC),
            label: name + ' — ' + (m.provider || 'unknown') + ' · ' + price
          };
        });

        // Free first, then by provider and name: the list is long, and the
        // models a newcomer should reach for are the ones that cost nothing.
        this.models.sort(function (a, b) {
          if (a.free !== b.free) return a.free ? -1 : 1;
          return (a.provider + a.label).localeCompare(b.provider + b.label);
        });

        // Keep whatever is configured selectable even if it was filtered out,
        // or the dropdown would silently show a different model as current.
        if (this.currentModel && !this.models.some(function (m) { return m.id === this.currentModel; }.bind(this))) {
          this.models.unshift({ id: this.currentModel, provider: '', free: false, label: this.currentModel + ' (current)' });
        }
      } catch (e) { this.models = []; }
      return this.models;
    },

    // A searchable list: the plain dropdown held hundreds of bare names and
    // could not be searched.
    modelPanel: false,
    modelQuery: '',

    async openModelPanel() {
      this.modelQuery = '';
      this.modelPanel = true;
      if (!this.models.length) await this.loadModels();
      this.$nextTick(function () { var el = document.getElementById('freeco-model-search'); if (el) el.focus(); });
    },

    // Every word of the query must appear in the name, id or provider.
    filteredModels() {
      var words = (this.modelQuery || '').toLowerCase().split(/\s+/).filter(Boolean);
      var list = this.models;
      if (words.length) {
        list = list.filter(function (m) {
          var hay = ((m.label || '') + ' ' + m.id + ' ' + (m.provider || '')).toLowerCase();
          return words.every(function (w) { return hay.indexOf(w) !== -1; });
        });
      }
      return list.slice(0, 80);
    },

    currentModelLabel() {
      var id = this.currentModel;
      var m = this.models.find(function (x) { return x.id === id; });
      return m ? (m.label || m.id) : (id || 'choose a model');
    },

    toggleModels: function () {
      this.showModels = !this.showModels;
      if (this.showModels && !this.models.length) this.loadModels();
    },

    modelNote: '',

    async chooseModel(m) {
      this.showModels = false;
      if (!this.agent) this._resolveAgent();
      if (!this.agent) { FreecoToast.error('No agent to switch.'); return; }
      try {
        // `this.agent` is {id, name}; the id is what the route wants. Building
        // the URL from the object produced /api/agents/[object Object]/model,
        // so switching model from here could never have worked.
        await FreecoAPI.put('/api/agents/' + this.agent.id + '/model',
          { provider: m.provider || undefined, model: m.id });
        this.currentModel = m.id;
        this.currentProvider = m.provider || '';
        this.modelNote = 'Now using ' + (m.label || m.id);
        FreecoToast.success('Now using ' + (m.label || m.id) + '.');
      } catch (e) {
        this.modelNote = '';
        FreecoToast.error('Could not switch model: ' + e.message);
      }
    },

    // ---- Conversation ergonomics -------------------------------------
    // Everything below exists because a chat you cannot copy from, correct,
    // retry or return to is a chat that loses your work. Preserving history
    // in the database was only half the job; this is the half that makes it
    // reachable.

    showHistory: false,
    sessions: [],
    sessionSearch: '',
    copiedId: null,

    get filteredSessions() {
      var q = (this.sessionSearch || '').toLowerCase().trim();
      if (!q) return this.sessions;
      return this.sessions.filter(function (s) {
        return ((s.label || '') + ' ' + (s.id || '')).toLowerCase().indexOf(q) !== -1;
      });
    },

    async loadSessions() {
      try {
        var data = await FreecoAPI.get('/api/sessions');
        var list = Array.isArray(data) ? data : (data.sessions || []);
        // Newest first: the conversation you want is nearly always recent.
        this.sessions = list.sort(function (a, b) {
          return String(b.updated_at || '').localeCompare(String(a.updated_at || ''));
        });
      } catch (e) { this.sessions = []; }
      return this.sessions;
    },

    // Called when the panel opens. A geometry saved on an external monitor
    // can be entirely off-screen on the laptop, so it is clamped before use.
    restoreGeometry: function () {
      this._clampToViewport();
    },

    toggleHistory: function () {
      this.showHistory = !this.showHistory;
      if (this.showHistory) this.loadSessions();
    },

    // Start fresh without destroying anything. The previous conversation stays
    // in history rather than being overwritten.
    //
    // The next message starts a new conversation on the server (see
    // `_deliver`). This used to clear only the window: the next message still
    // went to the conversation the CEO was in, and a title meant for the new
    // task renamed that one.
    newChat: function () {
      this.messages = [];
      this.steps = [];
      this.input = '';
      this.attachments = [];
      this._setConversation(null, null);
      this.showHistory = false;
      this._scroll();
    },

    // Remember which conversation this window is in, across reloads.
    _setConversation: function (sessionId, agentId) {
      this.sessionId = sessionId || null;
      this.sessionAgentId = sessionId ? (agentId || (this.agent && this.agent.id) || null) : null;
      try {
        if (this.sessionId) {
          localStorage.setItem('freeco-popup-session', JSON.stringify({ session_id: this.sessionId, agent_id: this.sessionAgentId }));
        } else {
          localStorage.removeItem('freeco-popup-session');
        }
      } catch (e) { /* no storage: the window just starts fresh next time */ }
    },

    // A stored message as this window draws it. The two endpoints spell the
    // role differently ("user" and "User").
    _fromStored: function (m) {
      var text = typeof m.content === 'string' ? m.content
               : (m.content && m.content.text) || '';
      var user = String(m.role || '').toLowerCase() === 'user';
      return { id: ++mId, role: user ? 'user' : 'freeco',
               ts: Date.parse(m.timestamp || '') || Date.now(),
               html: this._md ? this._md(text) : this._escape(text), raw: text };
    },

    // Put the conversation back after a reload.
    //
    // The window opened empty every time although every message was stored,
    // so a conversation looked lost until it was found again under History.
    // It reopens the conversation it was in; the first time, the CEO's own
    // current one, which is where this window used to write.
    _restoreConversation: async function () {
      if (this.messages.length || !this.agent) return;
      var saved = null;
      try { saved = JSON.parse(localStorage.getItem('freeco-popup-session') || 'null'); } catch (e) { saved = null; }
      try {
        var data = null;
        if (saved && saved.session_id) {
          data = await FreecoAPI.get('/api/sessions/' + encodeURIComponent(saved.session_id)).catch(function () { return null; });
        }
        if (!data) {
          data = await FreecoAPI.get('/api/agents/' + encodeURIComponent(this.agent.id) + '/session');
          if (data) data.agent_id = data.agent_id || this.agent.id;
        }
        // Typed into while this loaded: keep what is on screen.
        if (!data || this.messages.length) return;
        var self = this;
        var msgs = (data.messages || []).filter(function (m) {
          return String(m.role || '').toLowerCase() !== 'system';
        });
        this.messages = msgs.map(function (m) { return self._fromStored(m); })
          .filter(function (m) { return m.raw && m.raw.trim(); });
        if (data.session_id) this._setConversation(data.session_id, data.agent_id);
        this._scroll();
      } catch (e) { /* an empty window is still a working one */ }
    },

    // Rendered HTML down to the words, for anything that needs plain text.
    _strip: function (html) {
      var d = document.createElement('div');
      d.innerHTML = html || '';
      return (d.textContent || '').trim();
    },

    // ---- Message actions ------------------------------------------------
    // Reading a reply and being unable to keep it is a small, constant tax.
    // These are the four things people reach for and could not do here.

    // Plain text, not the rendered HTML: pasting markup into an editor is
    // never what someone means by "copy".
    copiedId: null,

    copyMessage: function (m) {
      var text = m.raw || this._plainText(m.html || '');
      var self = this;
      var done = function () {
        // The button swaps its own label to "Copied", so a toast on top of
        // that would say the same thing twice.
        self.copiedId = m.id;
        setTimeout(function () { if (self.copiedId === m.id) self.copiedId = null; }, 1500);
      };
      if (navigator.clipboard && window.isSecureContext) {
        navigator.clipboard.writeText(text).then(done, function () {
          FreecoToast.error('Could not copy');
        });
        return;
      }
      // http:// origins have no clipboard API, and the desktop app is often
      // served over plain http on localhost. Fall back rather than fail.
      try {
        var ta = document.createElement('textarea');
        ta.value = text;
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        document.body.removeChild(ta);
        done();
      } catch (e) { FreecoToast.error('Could not copy'); }
    },

    _plainText: function (html) {
      var d = document.createElement('div');
      d.innerHTML = html;
      return (d.textContent || '').trim();
    },

    // Ask again, without retyping. Drops this reply and everything after it,
    // so the retried answer lands where the old one was instead of the
    // transcript showing two answers to one question.
    retryFrom: async function (m) {
      if (this.sending) return;
      var i = this.messages.indexOf(m);
      if (i < 0) return;
      var prompt = null;
      for (var j = i; j >= 0; j--) {
        if (this.messages[j].role === 'user') { prompt = this.messages[j]; break; }
      }
      if (!prompt) return;
      this.messages = this.messages.slice(0, this.messages.indexOf(prompt));
      this.input = prompt.raw || this._plainText(prompt.html || '');
      await this.send();
    },

    // Edit and resend. Everything from that message onward goes, because the
    // replies that followed answered a question that no longer exists.
    editMessage: function (m) {
      if (this.sending) return;
      var i = this.messages.indexOf(m);
      if (i < 0) return;
      this.input = m.raw || this._plainText(m.html || '');
      this.messages = this.messages.slice(0, i);
      this._scroll();
      var el = document.getElementById('freeco-input');
      if (el) el.focus();
    },

    // ---- Search and export ----------------------------------------------
    msgSearch: '',

    get visibleMessages() {
      var q = (this.msgSearch || '').trim().toLowerCase();
      if (!q) return this.messages;
      var self = this;
      return this.messages.filter(function (m) {
        var t = (m.raw || self._plainText(m.html || '')).toLowerCase();
        return t.indexOf(q) !== -1;
      });
    },

    // Markdown, so the transcript stays readable anywhere it is opened.
    exportChat: function () {
      if (!this.messages.length) { FreecoToast.info('Nothing to export yet.'); return; }
      var self = this;
      var lines = ['# FreEco.ai conversation', '', '_' + new Date().toLocaleString() + '_', ''];
      this.messages.forEach(function (m) {
        var who = m.role === 'user' ? 'You' : 'Freeco';
        lines.push('### ' + who);
        lines.push(m.raw || self._plainText(m.html || ''));
        lines.push('');
      });
      var blob = new Blob([lines.join(String.fromCharCode(10))], { type: 'text/markdown;charset=utf-8' });
      var url = URL.createObjectURL(blob);
      var a = document.createElement('a');
      a.href = url;
      a.download = 'freeco-chat-' + new Date().toISOString().slice(0, 10) + '.md';
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      // Revoking immediately can cancel the download in some browsers.
      setTimeout(function () { URL.revokeObjectURL(url); }, 2000);
    },

    async openSession(id) {
      this.showHistory = false;
      try {
        var data = await FreecoAPI.get('/api/sessions/' + encodeURIComponent(id));
        var msgs = (data && (data.messages || data.session && data.session.messages)) || [];
        // Anything typed but not yet answered is not in the stored session, so
        // replacing the thread outright would discard it.
        var stillPending = this.messages.filter(function (m) { return m.pending || m.thinking; });
        this.messages = msgs.map(function (m) { return this._fromStored(m); }.bind(this));
        // Only the ones the stored session really lacks. A message that did
        // reach the server before the reload is already in `msgs`, and adding
        // it again would show it twice.
        var restoredText = {};
        this.messages.forEach(function (m) { if (m.raw) restoredText[m.raw.trim()] = true; });
        var missing = stillPending.filter(function (m) {
          return m.thinking || !m.raw || !restoredText[m.raw.trim()];
        });
        if (missing.length) {
          this.messages = this.messages.concat(missing);
        }
        // Messages typed here now go to this conversation, on the server too,
        // and to the agent it belongs to. Only the window switched before,
        // so the next message went to whichever conversation the CEO was in.
        this._setConversation(id, data && data.agent_id);
        this._scroll();
      } catch (e) {
        FreecoToast.error('Could not open that conversation: ' + e.message);
      }
    },

    // Rename a conversation. Auto-generated names are a starting point, and
    // the user's own name for something is always better than a guess.
    async renameSession(id, current) {
      var name = window.prompt('Name this conversation', current || '');
      if (name === null) return;
      try {
        await FreecoAPI.put('/api/sessions/' + encodeURIComponent(id) + '/label',
                              { label: name.trim() || null });
        await this.loadSessions();
      } catch (e) { FreecoToast.error('Rename failed: ' + e.message); }
    },

    _plain: function (m) {
      if (m.raw) return m.raw;
      var d = document.createElement('div');
      d.innerHTML = m.html || '';
      return d.textContent || '';
    },

    copyMessage: function (m) {
      var text = this._plain(m);
      var done = function () {
        this.copiedId = m.id;
        setTimeout(function () { this.copiedId = null; }.bind(this), 1500);
      }.bind(this);
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () {});
      } else {
        // Older browsers and non-secure origins have no clipboard API.
        var ta = document.createElement('textarea');
        ta.value = text; document.body.appendChild(ta); ta.select();
        try { document.execCommand('copy'); done(); } catch (e) {}
        document.body.removeChild(ta);
      }
    },

    copyConversation: function () {
      var out = this.messages.filter(function (m) { return !m.thinking; })
        .map(function (m) {
          return (m.role === 'user' ? 'You: ' : 'Freeco: ') + this._plain(m);
        }.bind(this)).join('\n\n');
      this.copyMessage({ id: -1, raw: out });
      FreecoToast.success('Conversation copied.');
    },

    exportConversation: function () {
      var out = this.messages.filter(function (m) { return !m.thinking; })
        .map(function (m) {
          return (m.role === 'user' ? '**You:** ' : '**Freeco:** ') + this._plain(m);
        }.bind(this)).join('\n\n');
      var blob = new Blob([out], { type: 'text/markdown' });
      var a = document.createElement('a');
      a.href = URL.createObjectURL(blob);
      a.download = 'freeco-conversation.md';
      a.click();
      setTimeout(function () { URL.revokeObjectURL(a.href); }, 1000);
    },

    // Retry drops the failed answer and re-sends the question, rather than
    // making the user retype it.
    retryFrom: function (m) {
      if (this.sending) return;
      var i = this.messages.indexOf(m);
      var q = null;
      for (var j = i; j >= 0; j--) {
        if (this.messages[j].role === 'user') { q = this.messages[j]; break; }
      }
      if (!q) return;
      this.messages = this.messages.slice(0, this.messages.indexOf(q));
      this.input = this._plain(q);
      this.attachments = (q.atts || []).slice();
      this.send();
    },

    // Edit rewinds to the question so a misunderstood request can be fixed at
    // the source instead of patched in a follow-up.
    editMessage: function (m) {
      if (this.sending) return;
      this.input = this._plain(m);
      this.attachments = (m.atts || []).slice();
      this.messages = this.messages.slice(0, this.messages.indexOf(m));
      this._scroll();
    },

    send: async function() {
      var text = (this.input || '').trim();
      var atts = this.attachments.slice();
      if (!text && !atts.length) return;
      // A key in the message goes to the vault, not to the model -- checked
      // before queueing too, so a queued message cannot carry one either.
      // Null means the user went back to edit: the text stays in the box.
      // `_guarding` keeps a second Enter during the check from sending twice.
      if (this._guarding) return;
      this._guarding = true;
      var guarded;
      try { guarded = await window.FreecoSecretGuard.check(text); } finally { this._guarding = false; }
      if (guarded === null) return;
      text = guarded;
      // A reply in flight must never block the user. Queue the message and send
      // it as soon as the current run finishes — being unable to correct or add
      // to a request while the agent works is how a misunderstood task runs to
      // completion unchallenged.
      // `_starting` closes the gap between pressing Enter and `sending`
      // becoming true.
      //
      // `sending` was only set further down, after an awaited call to the
      // session router -- so for as long as that request took, this guard saw
      // `sending === false` and a second Enter ran the whole path again. Every
      // extra press sent another copy of the message to the agent, and the
      // pause that invited those presses was the router call itself.
      //
      // No queue any more: every message is dispatched and runs on its own,
      // in parallel with whatever is already running. Only the moment between
      // Enter and the bubble appearing is guarded, against a double press.
      if (this._starting) return;
      this._starting = true;
      if (!this.agent) { this._resolveAgent(); }
      if (!this.agent) {
        this._starting = false;
        this.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
          html: 'You don’t have any agents yet. <a href="#" onclick="window.dispatchEvent(new CustomEvent(\'freeco-navigate\',{detail:\'agents\'}));return false;">Create your Freeco concierge agent</a> to get started.' });
        this.input = ''; this._scroll(); return;
      }

      // Show what was typed before anything is awaited.
      //
      // The bubble used to be pushed after the session router answered, so the
      // window sat unchanged for as long as that call took and the message
      // looked lost -- which is what prompted pressing Enter again.
      var bubbleHtml = this._escape(text);
      if (atts.length) {
        bubbleHtml += '<div class="freeco-att-row">' + atts.map(function(a) {
          return '<span class="freeco-att">📎 ' + a.name.replace(/</g, '&lt;') + '</span>';
        }).join('') + '</div>';
      }
      // `pending` marks a message the server's history does not contain yet, so
      // reloading or switching model cannot drop it.
      var sentMsg = { id: ++mId, role: 'user', ts: Date.now(), html: bubbleHtml, raw: text, atts: atts.slice(), pending: true };
      this.messages.push(sentMsg);
      this.input = '';
      this.attachments = [];
      this._scroll();
      // A new task gets its own session, named for the task.
      //
      // Everything used to land in one endless thread, so unrelated work piled
      // up together: the model carried irrelevant history into every answer and
      // nothing could be found again afterwards. Relatedness is judged by the
      // model rather than by a timer, because a follow-up seconds later belongs
      // to the same task while a fresh request right after an answer does not.
      // Failures here are silent and continue the current session, since a
      // housekeeping call must never stop a message being sent.
      // Keyed on the transcript, not on sessionId: that is only set when a past
      // conversation is opened from history, so it is null through all normal
      // chatting and a check on it would never fire.
      this._starting = false;
      // The CEO's dispatcher decides where this belongs: here, an existing
      // conversation with whichever agent holds that work, or a new task with
      // the right agent. It used to ask only "new topic or not", and only
      // for long messages, then deliver to the agent's current conversation
      // -- whichever chat had been used last -- so new tasks piled into it.
      //
      // On a timeout or any failure, it stays here.
      var recent = this.messages.slice(-7, -1).map(function (m) {
        return (m.role === 'user' ? 'User: ' : 'Assistant: ') + (m.raw || this._strip(m.html || ''));
      }.bind(this)).join('\n').slice(-2000);
      var decision = null;
      try {
        decision = await Promise.race([
          // Routed by the CEO itself, among the CEO's own conversations, with
          // the CEO's model -- which can take several seconds, so the cap is
          // twelve rather than four, past which it simply stays here.
          FreecoAPI.post('/api/dispatch', {
            message: text, context: recent, current_session_id: this.sessionId || '',
            agent_id: (this.agent && this.agent.id) || ''
          }).catch(function () { return null; }),
          new Promise(function (resolve) { setTimeout(function () { resolve(null); }, 12000); })
        ]);
      } catch (e) { decision = null; }
      if (!decision || !decision.action) decision = { action: 'here' };

      // Creating a project, company, team or hand is tedious to undo, so
      // that one is asked rather than done.
      if (decision.action === 'propose') {
        this._proposeDestination(sentMsg, text, atts,
          { title: decision.title, new_session: true, reason: decision.reason }, []);
        return;
      }
      this._deliver(decision, text, atts, sentMsg);
    },

    // ---- Delivery: one per message, each on its own connection ----
    //
    // A message is delivered where the dispatcher (or the user) chose, on a
    // socket of its own, and its reply streams into a bubble of its own. Any
    // number run at once; nothing waits for anything else.
    _deliveries: 0,

    _deliver: function (decision, text, atts, sentMsg) {
      var self = this;
      var a = decision.action;
      // "Here" is the conversation this window is in, with whichever agent
      // holds it -- the CEO, or one opened from History.
      var here = a === 'here';
      var agentId = decision.agent_id || (here && this.sessionAgentId) || (this.agent && this.agent.id);
      if (!agentId) return;
      var agentName = decision.agent_name || (this.agent && agentId === this.agent.id && this.agent.name) || 'agent';
      if (sentMsg) sentMsg.pending = false;

      // `parallel`: if the agent is busy and no conversation is named, a
      // worker copy takes this instead of it waiting (a `delegated` event).
      var payload = { type: 'message', content: text || '(see attached)', parallel: true };
      if (atts && atts.length) payload.attachments = atts.map(function (x) { return x.name; });
      if (a === 'session' && decision.session_id) {
        payload.session_id = decision.session_id;
      } else if (a === 'new_task') {
        payload.new_session = true;
        payload.title = decision.title || text.split('\n')[0].slice(0, 60);
      } else if (here) {
        // The popup keeps a conversation of its own. Without one yet it
        // starts one, rather than writing into whichever chat the agent's
        // own page has open.
        if (this.sessionId) payload.session_id = this.sessionId;
        else { payload.new_session = true; payload.title = decision.title || ''; }
      }

      // Say where it went, unless it simply continued here.
      if (!here) {
        var where = a === 'session' ? ('the “' + (decision.title || 'existing') + '” conversation')
                  : a === 'new_task' ? ('a new conversation “' + (payload.title || 'new task') + '”')
                  : 'its current conversation';
        this.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
          html: '→ <strong>' + this._escape(agentName) + '</strong>, ' + this._escape(where) +
                (decision.reason ? ' <span class="text-dim">— ' + this._escape(decision.reason) + '</span>' : '') +
                ' <a href="#" onclick="window.dispatchEvent(new CustomEvent(\'freeco-open-agent\',{detail:' +
                JSON.stringify(agentId).replace(/"/g, '&quot;') + '}));return false;">Open that chat</a>' });
      }
      // New work also goes on the task board, where it can be found later.
      if (a === 'new_task') {
        FreecoAPI.post('/api/agents/' + agentId + '/tasks',
          { title: payload.title, description: text }).catch(function () {});
      }

      var d = { agentId: agentId, agentName: agentName, here: here, raw: '', done: false,
                bubble: { id: ++mId, role: 'freeco', ts: Date.now(), html: '<span class="freeco-typing">• • •</span>', thinking: true } };
      this.messages.push(d.bubble);
      this._live = (this._live || []).filter(function (x) { return !x.done; });
      this._live.push(d);
      this._deliveries++;
      this.sending = true;
      this._scroll();

      if (!FreecoAPI.agentSocket) { this._deliverByPost(d, payload); return; }
      d.sock = FreecoAPI.agentSocket(agentId, {
        onMessage: function (ev) { self._onDeliveryEvent(d, ev); },
        onClose: function () { if (!d.done) self._finishDelivery(d, '', 'The connection closed before a reply.'); }
      });
      if (!d.sock.send(payload)) { d.sock.close(); this._deliverByPost(d, payload); }
    },

    // Without a socket: the blocking request, same destination.
    _deliverByPost: async function (d, payload) {
      try {
        var sid = payload.session_id;
        if (!sid && payload.new_session) {
          // Opened without making it the agent's current conversation.
          var created = await FreecoAPI.post('/api/agents/' + d.agentId + '/sessions',
            { label: payload.title || null, switch: false });
          sid = created && created.session_id;
          if (sid) this._onDeliveryEvent(d, { type: 'session', session_id: sid });
        }
        var body = { message: payload.content };
        if (sid) body.session_id = sid;
        if (payload.attachments) body.attachments = payload.attachments;
        var res = await FreecoAPI.post('/api/agents/' + d.agentId + '/message', body);
        this._finishDelivery(d, (res && res.response) || '(no reply)');
      } catch (e) {
        this._finishDelivery(d, '', e.message || 'request failed');
      }
    },

    _onDeliveryEvent: function (d, ev) {
      var t = ev && ev.type;
      if (t === 'session') {
        // The popup's own conversation now exists: follow-ups go there.
        // A worker's conversation is the worker's, not the popup's.
        if (d.here && !d.delegated && ev.session_id) this._setConversation(ev.session_id, d.agentId);
        return;
      }
      if (t === 'delegated') {
        d.delegated = true;
        this.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
          html: this._escape(d.agentName) + ' is busy, so <strong>' + this._escape(ev.agent_name || 'a worker') +
                '</strong> took this in parallel; it sleeps again when done.' });
        this._scroll();
        return;
      }
      if (t === 'phase' && ev.phase === 'fallback') {
        // A backup model took over: say so, so its answer is not read as
        // coming from the model the agent was set to use.
        this.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
          html: 'Backup model: ' + this._escape(ev.detail || 'another model answered') });
        this._scroll();
        return;
      }
      if (t === 'phase') {
        if (ev.phase && ev.phase !== 'done') this._step(ev.phase + (ev.detail ? ': ' + ev.detail : ''), 'phase');
        return;
      }
      if (t === 'tool_start') { this._step('running ' + (ev.tool || 'tool'), 'tool'); return; }
      if (t === 'tool_end' || t === 'tool_result') {
        if (ev.tool) this._step('finished ' + ev.tool + (ev.is_error ? ' (failed)' : ''), 'tool');
        return;
      }
      if (t === 'text_delta') {
        d.raw += (ev.text || ev.delta || '');
        d.bubble.thinking = false;
        d.bubble.html = this._md(d.raw);
        this.messages = this.messages.slice();
        this._scroll();
        return;
      }
      if (t === 'response' || t === 'message' || t === 'silent_complete') {
        this._finishDelivery(d, ev.content || ev.response || d.raw);
        return;
      }
      if (t === 'error') {
        this._finishDelivery(d, '', ev.content || ev.message || ev.error || 'unknown error');
      }
    },

    _finishDelivery: function (d, reply, error) {
      if (d.done) return;
      d.done = true;
      if (d.sock) { try { d.sock.close(); } catch (e) { /* already closed */ } }
      d.bubble.thinking = false;
      if (error) {
        d.bubble.role = 'system';
        d.bubble.html = 'Something went wrong: ' + this._escape(error);
      } else {
        var full = reply || d.raw || '(no reply)';
        d.bubble.html = this._md(full);
        if (this.voiceOut) this.speak(full);
      }
      this.messages = this.messages.slice();
      this._deliveries = Math.max(0, this._deliveries - 1);
      this.sending = this._deliveries > 0;
      if (!this.sending) this.steps = [];
      this._scroll();
    },

    // Carry an action out of this window: drag it, or copy it.
    //
    // The assistant is only reachable from its own window, so anything it can
    // do stops at the edge of the page. These build the same request in every
    // form another place understands -- a terminal wants a command, a browser
    // or phone wants a link, a document wants a labelled anchor -- and a drag
    // carries all of them at once, letting the destination pick.
    //
    // The link only ever prefills the box. A link that sent on open would let
    // any page put words in the user's mouth.
    _actionText: function (kind) {
      var t = (this.input || '').trim();
      if (!t && this.messages.length) {
        for (var i = this.messages.length - 1; i >= 0; i--) {
          if (this.messages[i].role === 'user' && this.messages[i].raw) { t = this.messages[i].raw; break; }
        }
      }
      if (kind === 'translate') {
        return 'Translate this and reply with the translation only:\n\n' + (t || '<paste text here>');
      }
      return t || 'Ask FreEco.ai: ';
    },

    actionLink: function (kind) {
      var base = window.location.origin + window.location.pathname;
      var q = 'ask=' + encodeURIComponent(this._actionText(kind));
      if (this.agent && this.agent.id) q += '&agent=' + encodeURIComponent(this.agent.id);
      return base + '?' + q;
    },

    actionShell: function (kind) {
      var id = (this.agent && this.agent.id) || '<agent-id>';
      var body = JSON.stringify({ message: this._actionText(kind) });
      // Single-quoted for a POSIX shell, with embedded quotes closed and
      // reopened, so it survives copy-paste into a terminal unedited.
      return "curl -s -X POST " + window.location.origin + "/api/agents/" + id + "/message" +
             " -H 'Content-Type: application/json'" +
             " -d '" + body.replace(/'/g, "'\\''") + "'";
    },

    onActionDrag: function (ev, kind) {
      if (!ev || !ev.dataTransfer) return;
      var label = kind === 'translate' ? 'Translate with FreEco.ai'
                : kind === 'shell' ? 'Run via FreEco.ai'
                : 'Ask FreEco.ai';
      var link = this.actionLink(kind);
      try {
        // Every flavour at once; the destination keeps whichever it understands.
        ev.dataTransfer.setData('text/uri-list', link);
        ev.dataTransfer.setData('text/html', '<a href="' + link + '">' + label + '</a>');
        ev.dataTransfer.setData('text/plain', kind === 'shell' ? this.actionShell(kind) : link);
        ev.dataTransfer.effectAllowed = 'copyLink';
      } catch (e) { /* some targets refuse extra flavours */ }
    },

    copyAction: async function (kind) {
      var text = kind === 'shell' ? this.actionShell(kind) : this.actionLink(kind);
      try {
        await navigator.clipboard.writeText(text);
        if (typeof FreecoToast !== 'undefined') {
          FreecoToast.success(kind === 'shell' ? 'Command copied' : 'Link copied');
        }
      } catch (e) {
        if (typeof FreecoToast !== 'undefined') FreecoToast.error('Could not copy');
      }
    },

    // A message waiting for the user to say where it should go.
    //
    // The popup's job is to put work where that work already lives, and only
    // the user can settle that: a message about the grant may belong in the
    // grant thread, in a new one, or right here. Nothing is delivered, and no
    // project or company is created, until one of these is clicked.
    pendingRoute: null,

    _proposeDestination: function (sentMsg, text, atts, verdict, candidates) {
      this.pendingRoute = {
        text: text,
        atts: atts,
        msg: sentMsg,
        title: (verdict && verdict.title) || '',
        newTask: !!(verdict && verdict.new_session),
        reason: (verdict && verdict.reason) || '',
        candidates: candidates.slice(0, 3)
      };
      this._scroll();
    },

    // Deliver where it already was.
    routeHere: function () {
      var r = this.pendingRoute;
      if (!r) return;
      this.pendingRoute = null;
      if (this.messages.indexOf(r.msg) === -1) this.messages.push(r.msg);
      this._deliver({ action: 'here' }, r.text, r.atts, r.msg);
    },

    // A new task: on the task board, worked on in a new conversation on the
    // server named for it. This used to clear the popup and then write into
    // the agent's current conversation, so the "new" task joined an old one.
    routeNewTask: function () {
      var r = this.pendingRoute;
      if (!r) return;
      this.pendingRoute = null;
      if (this.messages.indexOf(r.msg) === -1) this.messages.push(r.msg);
      this._deliver({ action: 'new_task', title: r.title || r.text.split('\n')[0].slice(0, 60) },
        r.text, r.atts, r.msg);
    },

    // Put the message back in the box rather than losing what was typed.
    routeCancel: function () {
      var r = this.pendingRoute;
      if (!r) return;
      this.pendingRoute = null;
      this.messages = this.messages.filter(function (m) { return m !== r.msg; });
      this.input = r.text;
      this.attachments = r.atts || [];
      this._scroll();
    },

    // Create a project or a company, then carry the message into it.
    //
    // The agent holds `project_create` and `company_create`; this asks for the
    // name and instructs it, rather than inventing a second path to the same
    // tools. Named explicitly by the user, because a wrongly created company is
    // tedious to undo and nothing here should guess at one.
    routeNewProject: function () { this._routeNewContainer('project'); },
    routeNewCompany: function () { this._routeNewContainer('company'); },
    routeNewTeam: function () { this._routeNewContainer('team'); },
    routeNewHand: function () { this._routeNewContainer('hand'); },

    // Asked of the CEO in a new conversation of its own, which it then works
    // in: it holds the tools for each of these and checks what exists first.
    _routeNewContainer: function (kind) {
      var r = this.pendingRoute;
      if (!r) return;
      var suggested = r.title || '';
      var name = window.prompt('Name for the new ' + kind + ':', suggested);
      if (name === null) return;            // cancelled: leave the card open
      name = String(name).trim();
      if (!name) return;
      this.pendingRoute = null;
      if (this.messages.indexOf(r.msg) === -1) this.messages.push(r.msg);
      var instruction = kind === 'hand'
        ? 'Set up a new hand (an automation) named "' + name + '" with your hand tools -- ' +
          'check the available hands first and reuse one if it fits -- then carry out the ' +
          'request below with it. Tell me what you activated.\n\n' + r.text
        : 'Create a ' + kind + ' named "' + name + '" with the right tool (check first that ' +
          'it does not exist already), then carry out the request below inside it. Tell me the ' +
          kind + ' id.\n\n' + r.text;
      this._deliver({ action: 'new_task', title: name }, instruction, r.atts, r.msg);
    },

    // Deliver into another agent's conversation, and leave a way to follow it.
    routeToThread: function (c) {
      var r = this.pendingRoute;
      if (!r) return;
      this.pendingRoute = null;
      this._deliver({ action: c.session_id ? 'session' : 'agent', agent_id: c.agent_id,
                      agent_name: c.agent_name, session_id: c.session_id, title: c.label },
                    r.text, r.atts, r.msg);
    },

    _step: function(text, kind) {
      this.steps.push({ text: text, kind: kind || 'note' });
      if (this.steps.length > 40) this.steps.shift();
      this.$nextTick(function() {
        var el = document.getElementById('freeco-steps');
        if (el) el.scrollTop = el.scrollHeight;
      });
    },

    // ---- Permission requests, answered right here ----
    // Approvals used to live on a separate page, so a task would sit blocked
    // while the user waited in the chat with no idea anything was needed.
    async loadApprovals() {
      try {
        var data = await FreecoAPI.get('/api/approvals');
        var list = Array.isArray(data) ? data : (data.approvals || data.pending || []);
        this.approvals = list.filter(function(a) {
          var s = (a.status || a.state || 'pending').toLowerCase();
          return s === 'pending' || s === 'waiting';
        });
      } catch (e) { /* leave whatever we had */ }
    },

    // decision: 'once' | 'always' | 'deny' | 'pause'
    async answerApproval(id, decision) {
      // "Pause" is a local hold: leave the request pending and freeze agents so
      // the user can think without the task racing ahead or being denied.
      if (decision === 'pause') {
        try { await Alpine.store('app').toggleEmergencyFreeze(); } catch (e) { /* optional */ }
        this.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
          html: 'Paused. The request is still waiting — answer it when you are ready.' });
        this._scroll();
        return;
      }
      var path = decision === 'deny' ? '/reject' : '/approve';
      try {
        // 'always' additionally remembers the choice, when the server supports it.
        await FreecoAPI.post('/api/approvals/' + encodeURIComponent(id) + path,
          decision === 'always' ? { remember: true, scope: 'always' } : {});
        this.approvals = this.approvals.filter(function(a) { return (a.id || a.request_id) !== id; });
        var label = decision === 'always' ? 'Allow always' : (decision === 'deny' ? 'Deny' : 'Allow once');
        this.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
          html: 'You chose <strong>' + label + '</strong>.' });
        this._scroll();
        try { Alpine.store('app').refreshApprovals(); } catch (e) { /* optional */ }
      } catch (e) {
        FreecoToast.error('Could not record that: ' + (e.message || 'error'));
      }
    },

    // Stop a run in progress — the whole point of showing the steps.
    // Every delivery still running is stopped, on whichever agent it went to.
    stopRun: async function() {
      var live = (this._live || []).filter(function (d) { return !d.done; });
      var agents = {};
      live.forEach(function (d) { agents[d.agentId] = true; });
      if (this.agent) agents[this.agent.id] = true;
      var failed = false;
      await Promise.all(Object.keys(agents).map(function (id) {
        return FreecoAPI.post('/api/agents/' + id + '/stop', {}).catch(function () { failed = true; });
      }));
      var self = this;
      live.forEach(function (d) { self._finishDelivery(d, '', 'Stopped.'); });
      if (failed) FreecoToast.error('Could not stop every agent.');
      this._live = [];
      this._deliveries = 0;
      this.sending = false;
      this.steps = [];
      this._scroll();
    },

    // ---- Voice (hold-to-talk) ----
    startVoice: async function() {
      if (this.recording) return;

      // Preferred path: the browser's own speech recognition. It needs no API
      // key, no server and no Whisper install, so voice input works out of the
      // box. Only if it is unavailable do we fall back to record-and-upload,
      // which requires a speech-to-text service to be configured.
      var SR = window.SpeechRecognition || window.webkitSpeechRecognition;
      var cfg = window.FreecoVoiceCfg;
      // Skip the recogniser entirely once it has failed for a reason that will
      // not change on the next press. Brave ships the object and removed the
      // service behind it, so without this the widget fails identically every
      // time and never reaches the path that would have worked.
      if (SR && !(cfg && cfg.browserSttBroken())) {
        var self = this;
        try {
          var recog = new SR();
          recog.lang = (cfg && cfg.lang()) || navigator.language || 'en-US';
          // continuous: keep listening across natural pauses. With it off the
          // recogniser stops at the first silence, which chopped requests
          // mid-sentence. interimResults lets the text appear while speaking so
          // a mishearing is visible immediately rather than after the fact.
          recog.interimResults = true;
          recog.maxAlternatives = 1;
          recog.continuous = true;

          // Ask for on-device recognition explicitly.
          //
          // The Web Speech API is server-side BY DEFAULT: Chrome streams the
          // microphone to Google and sends back a transcript, and Google
          // documents neither how long that audio is retained nor whether the
          // logging can be turned off. Chrome 139 added an opt-in local mode,
          // but a page that does not ask for it gets the server every time.
          //
          // So this is not a nicety. In a product that blocks cloud voices on
          // privacy grounds, dictating into the assistant must not quietly be
          // the one feature that ships your voice to a third party.
          try {
            recog.processLocally = true;
          } catch (e) { /* older browsers ignore the property entirely */ }
          self.sttOnDevice = null;
          if (SR.availableOnDevice) {
            Promise.resolve(SR.availableOnDevice(recog.lang))
              .then(function (state) {
                // 'available' is the only answer that means audio stays here.
                self.sttOnDevice = (state === 'available' || state === true);
                if (!self.sttOnDevice) self._warnCloudDictation();
              })
              .catch(function () { self.sttOnDevice = false; self._warnCloudDictation(); });
          } else {
            // No availableOnDevice means a browser predating local mode, so
            // recognition is server-side however the flag above was set.
            self.sttOnDevice = false;
            self._warnCloudDictation();
          }
          recog.onresult = function(ev) {
            // With continuous + interim results, only results marked final are
            // settled text; the rest is the in-progress guess. Keep the settled
            // part and append the live guess so the box tracks speech in real
            // time without losing anything already recognised.
            var settled = '', live = '';
            for (var i = 0; i < ev.results.length; i++) {
              var r = ev.results[i];
              if (r.isFinal) settled += r[0].transcript;
              else live += r[0].transcript;
            }
            var said = (settled + live).trim();
            // Shown for review, never auto-sent. Speech recognition mishears
            // words ("YAK"), and auto-sending meant a whole task ran on a
            // misheard instruction before the user could see it.
            if (said) {
              self.input = said;
              self.awaitingConfirm = true;
            }
          };
          recog.onerror = function(ev) {
            self.recording = false;
            var why = (ev && ev.error) || 'unknown';
            var vc = window.FreecoVoiceCfg;
            if (vc && vc.isPermanentSttError(why)) {
              // Not a passing failure: this browser will answer the same way
              // every time. Remember it and say what happens next, rather than
              // printing an error code the user can do nothing with.
              vc.markBrowserSttBroken();
              self.messages.push({
                id: ++mId, role: 'system', ts: Date.now(),
                html: 'This browser cannot transcribe ' +
                      self._escape(recog.lang) + ' itself (' + self._escape(why) + '). ' +
                      'Press the microphone again and the recording will be sent to ' +
                      'FreEco.ai to transcribe instead. Set a different dictation ' +
                      'language in Settings if that is the problem.'
              });
              self._scroll();
            } else if (why === 'not-allowed') {
              if (typeof FreecoToast !== 'undefined') FreecoToast.error('Microphone access denied');
            } else if (why !== 'aborted' && why !== 'no-speech') {
              self.messages.push({ id: ++mId, role: 'system', ts: Date.now(),
                html: 'Voice input failed (' + self._escape(why) + '). You can type instead.' });
              self._scroll();
            }
          };
          recog.onend = function() { self.recording = false; if (self._timer) { clearInterval(self._timer); self._timer = null; } };
          this._recog = recog;
          recog.start();
          this.recording = true;
          this.recordingTime = 0;
          this._timer = setInterval(function() { self.recordingTime++; }, 1000);
          return;
        } catch (e) {
          this._recog = null; // fall through to the upload path
        }
      }

      // No SpeechRecognition here (Firefox does not implement it). Recording and
      // uploading still works, but only if a speech-to-text service is
      // configured — so say that once, up front, in terms the user can act on,
      // instead of letting them record and then hit a config-file error.
      if (!this._warnedNoSR) {
        this._warnedNoSR = true;
        this.messages.push({
          id: ++mId, role: 'system', ts: Date.now(),
          // Ordered by where the audio actually goes, not by convenience.
          // The previous wording called Chrome the "free, no key" option, which
          // read as the private one -- but the Web Speech API is server-side by
          // default, so that was recommending the path that ships the user's
          // voice to Google. Both remaining options are cloud services and are
          // named as such.
          html: 'This browser has no built-in speech recognition (Firefox does not implement it). ' +
                '<strong>Both ways forward send your recording somewhere</strong>, so pick knowingly:' +
                '<br>&bull; <strong>Stays on this machine:</strong> run a local Whisper server and point ' +
                '<code>[media].audio_base_url</code> at it. Works in any browser, and is the only option ' +
                'that keeps confidential dictation off someone else\'s servers.' +
                '<br>&bull; <strong>Goes to a company:</strong> add a transcription key in ' +
                '<a href="#" onclick="window.dispatchEvent(new CustomEvent(\'freeco-navigate\',{detail:\'settings\'}));return false;">Settings → Providers</a>. ' +
                'Every recording is uploaded and may be retained.' +
                '<br>Chrome and Edge can transcribe on-device from version 139, but only when the page ' +
                'asks -- FreEco.ai does, and tells you if the browser refuses.' +
                '<br><em>Recording anyway; it will work if transcription is already configured.</em>'
        });
        this._scroll();
      }

      if (!navigator.mediaDevices || !window.MediaRecorder) {
        if (typeof FreecoToast !== 'undefined') FreecoToast.error('Voice not supported in this browser');
        return;
      }
      var self = this;
      try {
        var stream = await navigator.mediaDevices.getUserMedia({ audio: true });
        var mime = MediaRecorder.isTypeSupported('audio/webm;codecs=opus') ? 'audio/webm;codecs=opus'
                 : MediaRecorder.isTypeSupported('audio/webm') ? 'audio/webm' : 'audio/ogg';
        this._chunks = [];
        this._rec = new MediaRecorder(stream, { mimeType: mime });
        this._rec.ondataavailable = function(e) { if (e.data.size > 0) self._chunks.push(e.data); };
        this._rec.onstop = function() { stream.getTracks().forEach(function(t) { t.stop(); }); self._voiceDone(); };
        this._rec.start(250);
        this.recording = true;
        this.recordingTime = 0;
        this._timer = setInterval(function() { self.recordingTime++; }, 1000);
        this._dictationBase = (this.input || '').trim();
        this._liveBusy = false;
        this._liveTimer = setInterval(function() { self._liveTranscribe(); }, 2000);
      } catch (e) {
        if (typeof FreecoToast !== 'undefined') FreecoToast.error('Microphone access denied');
      }
    },
    stopVoice: function() {
      if (!this.recording) return;
      // Browser speech recognition path
      if (this._recog) {
        try { this._recog.stop(); } catch (e) { /* ignore */ }
        this._recog = null;
        this.recording = false;
        if (this._timer) { clearInterval(this._timer); this._timer = null; }
        return;
      }
      if (!this._rec) return;
      this._rec.stop();
      this.recording = false;
      if (this._timer) { clearInterval(this._timer); this._timer = null; }
    },
    // The words in some audio, from local speech-to-text. Nothing is stored.
    _transcribeBlob: async function(blob) {
      var headers = { 'Content-Type': (blob.type || 'audio/webm').split(';')[0] };
      var token = FreecoAPI.getToken && FreecoAPI.getToken();
      if (token) headers['Authorization'] = 'Bearer ' + token;
      var res = await fetch('/api/transcribe', { method: 'POST', headers: headers, body: blob });
      var data = {};
      try { data = await res.json(); } catch (e) { /* not JSON */ }
      if (!res.ok) throw new Error(data.error || ('transcription failed (' + res.status + ')'));
      return (data.text || '').trim();
    },

    // Type the words into the box while the user is still speaking.
    _liveTranscribe: async function() {
      if (!this.recording || this._liveBusy || !this._chunks.length) return;
      this._liveBusy = true;
      try {
        var said = await this._transcribeBlob(new Blob(this._chunks, { type: this._chunks[0].type || 'audio/webm' }));
        if (this.recording && said) this.input = (this._dictationBase ? this._dictationBase + ' ' : '') + said;
      } catch (e) { /* the final pass reports a real failure */ }
      this._liveBusy = false;
    },

    _voiceDone: async function() {
      if (this._liveTimer) { clearInterval(this._liveTimer); this._liveTimer = null; }
      if (!this._chunks.length || !this.agent) return;
      var blob = new Blob(this._chunks, { type: this._chunks[0].type || 'audio/webm' });
      this._chunks = [];
      if (blob.size < 100) return;
      var said = '';
      var failure = '';
      try { said = await this._transcribeBlob(blob); } catch (e) { failure = e.message || ''; }
      if (said) {
        // Only the words, sent as if typed. No audio file is attached.
        this.input = (this._dictationBase ? this._dictationBase + ' ' : '') + said;
        this._dictationBase = '';
        this.send();
      } else {
        this.messages.push({
          id: ++mId, role: 'system', ts: Date.now(),
          html: this._escape(failure || 'Could not transcribe that audio. Check your speech-to-text setup in Settings, or type instead.')
        });
        this._scroll();
      }
    },
    voiceTime: function() {
      var m = Math.floor(this.recordingTime / 60), s = this.recordingTime % 60;
      return (m < 10 ? '0' : '') + m + ':' + (s < 10 ? '0' : '') + s;
    },

    // ---- Spoken replies (offline browser TTS) ----
    showVoiceMenu: false,
    voiceList: [],
    voiceName: (function() { try { return localStorage.getItem('freeco-voice-name') || ''; } catch (e) { return ''; } })(),

    // Every voice the OS offers, English first, so the user can actually choose
    // instead of being stuck with whatever we guessed.
    refreshVoiceList: function() {
      if (!window.speechSynthesis) { this.voiceList = []; return; }
      var all = window.speechSynthesis.getVoices() || [];
      // PRIVACY: a voice named "... Online (Natural)" is synthesised on
      // Microsoft's servers, which means the text Freeco speaks is sent to
      // them. `localService` is the spec's authoritative flag for on-device
      // synthesis; the name check is a belt-and-braces fallback for engines
      // that report it wrongly. Cloud voices are never promoted and are
      // labelled, so choosing one is a deliberate, informed act.
      var isCloud = function(v) {
        return v.localService === false || /\bonline\b/i.test(v.name || '');
      };
      var isNat = function(v) { return /natural|neural|premium|enhanced|siri/i.test(v.name || ''); };
      var isEn = function(v) { return /^en(-|_|$)/i.test(v.lang || ''); };
      // Order: local natural first, then other local, then anything cloud.
      var rank = function(v) {
        return (isCloud(v) ? 8 : 0) + (isNat(v) ? 0 : 2) + (isEn(v) ? 0 : 1);
      };
      this.voiceList = all.slice().sort(function(a, b) { return rank(a) - rank(b); })
        .map(function(v) {
          return {
            name: v.name,
            lang: v.lang,
            cloud: isCloud(v),
            natural: isNat(v) && !isCloud(v)
          };
        });
      // Only LOCAL natural voices count as "you already have good voices".
      this.hasNatural = this.voiceList.some(function(v) { return v.natural; });
    },
    hasNatural: false,

    // Speak a short sample so the user can hear a voice before choosing it.
    previewVoice: function(name) {
      if (!window.speechSynthesis) return;
      try { window.speechSynthesis.cancel(); } catch (e) { /* ignore */ }
      var v = (window.speechSynthesis.getVoices() || []).find(function(x) { return x.name === name; });
      var u = new SpeechSynthesisUtterance("Hi, I'm Freeco. This is how I sound.");
      if (v) u.voice = v;
      u.rate = 1.0; u.pitch = 0.95;
      window.speechSynthesis.speak(u);
    },

    // Cloud voices are OFF unless the user deliberately unlocks them: selecting
    // one means every word Freeco says is transmitted to a third party. A label
    // is not enough — the safe thing must be the default, and the unsafe thing
    // must take a conscious act.
    allowCloudVoices: false,

    unlockCloudVoices: function() {
      var ok = window.confirm(
        'Cloud voices send everything Freeco says to a third-party server to be spoken.\n\n' +
        'That includes anything private in its replies: names, finances, health, business plans.\n\n' +
        'Local voices never transmit anything. Enable cloud voices anyway?'
      );
      if (ok) this.allowCloudVoices = true;
    },

    chooseVoice: function(name) {
      var v = (window.speechSynthesis.getVoices() || []).find(function(x) { return x.name === name; });
      var entry = this.voiceList.find(function(x) { return x.name === name; });
      if (entry && entry.cloud && !this.allowCloudVoices) {
        this.unlockCloudVoices();
        if (!this.allowCloudVoices) return; // declined: keep the local voice
      }
      this.voiceName = name;
      try { localStorage.setItem('freeco-voice-name', name); } catch (e) { /* ignore */ }
      this._voice = v || null;
      this.showVoiceMenu = false;
      this.previewVoice(name);
    },

    // Honour an explicit choice; otherwise fall back to a sensible default.
    _pickVoice: function() {
      if (!window.speechSynthesis) return null;
      var voices = window.speechSynthesis.getVoices() || [];
      if (!voices.length) return null;
      // Never auto-select a voice that ships text off the machine. Only an
      // explicit, confirmed choice can do that.
      var allowCloud = this.allowCloudVoices;
      var safe = voices.filter(function(v) {
        return allowCloud || (v.localService !== false && !/\bonline\b/i.test(v.name || ''));
      });
      if (!safe.length) safe = voices; // nothing local available at all
      var want = this.voiceName;
      if (want) {
        var chosen = safe.find(function(v) { return v.name === want; });
        if (chosen) return chosen;
      }
      var en = safe.filter(function(v) { return /^en(-|_|$)/i.test(v.lang || ''); });
      var pool = en.length ? en : safe;
      // Preference order: clear, warm voices. "onyx"-style names first.
      var prefer = ['onyx', 'david', 'guy', 'daniel', 'james', 'george', 'ryan', 'brian', 'aaron', 'fred', 'male'];
      for (var i = 0; i < prefer.length; i++) {
        var hit = pool.find(function(v) { return (v.name || '').toLowerCase().indexOf(prefer[i]) !== -1; });
        if (hit) return hit;
      }
      var female = /zira|female|susan|hazel|linda|catherine|samantha|victoria|karen|moira|tessa|fiona/i;
      var notFemale = pool.find(function(v) { return !female.test(v.name || ''); });
      return notFemale || pool[0];
    },

    speak: function(text) {
      // One cleaner for both chats, so they read a reply the same way.
      var cfg = window.FreecoVoiceCfg;
      var clean = cfg ? cfg.cleanForSpeech(text)
                      : String(text || '').replace(/[*_`#>|]/g, '').trim();
      if (!clean) return;
      // The local voices first; the browser's only when there is none.
      if (cfg) {
        if (window.speechSynthesis) { try { window.speechSynthesis.cancel(); } catch (e) { /* ignore */ } }
        var me = this;
        cfg.speakLocal(clean, {
          onstart: function() { me.speaking = true; me.paused = false; },
          onend: function() { me.speaking = false; me.paused = false; }
        }).then(function(ok) { if (!ok) me._speakBrowser(clean); });
        return;
      }
      this._speakBrowser(clean);
    },

    // Read clean text with the browser's own voices.
    _speakBrowser: function(clean) {
      if (!window.speechSynthesis || !window.SpeechSynthesisUtterance) return;
      try { window.speechSynthesis.cancel(); } catch (e) { /* ignore */ }
      if (!this._voice) this._voice = this._pickVoice();
      var self = this;

      // Speak the WHOLE reply. Two things used to cut it off:
      //  - it was hard-truncated to 600 characters here;
      //  - Chrome silently stops a single utterance after roughly 15 seconds.
      // Splitting on sentence boundaries and queueing the pieces fixes both,
      // and gives natural pauses between sentences.
      var chunks = clean.match(/[^.!?]{1,180}([.!?]+|$)\s*/g) || [clean];
      this._queueLen = chunks.length;
      chunks.forEach(function(part, idx) {
        var u = new SpeechSynthesisUtterance(part.trim());
        if (self._voice) u.voice = self._voice;
        u.rate = 1.0;
        u.pitch = 0.95;
        u.volume = 1.0;
        if (idx === 0) u.onstart = function() { self.speaking = true; self.paused = false; };
        if (idx === chunks.length - 1) {
          u.onend = function() { self.speaking = false; self.paused = false; };
        }
        u.onerror = function() { self.speaking = false; self.paused = false; };
        window.speechSynthesis.speak(u);
      });
      return;
    },

    stopSpeaking: function() {
      if (window.FreecoVoiceCfg) window.FreecoVoiceCfg.stopLocal();
      try { window.speechSynthesis.cancel(); } catch (e) { /* ignore */ }
      this.speaking = false;
      this.paused = false;
    },

    toggleVoiceOut: function() {
      this.voiceOut = !this.voiceOut;
      try { localStorage.setItem('freeco-voice-out', this.voiceOut ? 'on' : 'off'); } catch (e) { /* ignore */ }
      if (!this.voiceOut) this.stopSpeaking();
    },

    // Pause / resume the current spoken reply (go/pause/stop controls).
    pauseSpeaking: function() {
      if (window.FreecoVoiceCfg && window.FreecoVoiceCfg.pauseLocal()) { this.paused = true; return; }
      try { window.speechSynthesis.pause(); this.paused = true; } catch (e) { /* ignore */ }
    },
    resumeSpeaking: function() {
      if (window.FreecoVoiceCfg && window.FreecoVoiceCfg.resumeLocal()) { this.paused = false; return; }
      try { window.speechSynthesis.resume(); this.paused = false; } catch (e) { /* ignore */ }
    },

    // ---- Window: full-screen, move, resize ----
    toggleFullscreen: function() {
      this.fullscreen = !this.fullscreen;
      var self = this; this.$nextTick(function() { self._scroll(); });
    },
    // Computed inline style for the panel based on window state.
    // Written on mouse-up rather than on every mouse-move: dragging fires
    // hundreds of events and localStorage is synchronous, so saving during the
    // drag makes the panel stutter.
    _saveGeometry: function () {
      try {
        localStorage.setItem('freeco-widget-pos', JSON.stringify(this.pos));
        localStorage.setItem('freeco-widget-size', JSON.stringify(this.size));
        localStorage.setItem('freeco-widget-moved', this.moved ? '1' : '0');
      } catch (e) { /* nothing to do if storage is unavailable */ }
    },

    // A position saved on a large monitor can land completely off-screen on a
    // laptop. Clamp on restore so the widget is always reachable.
    _clampToViewport: function () {
      if (!this.moved) return;
      this.pos = {
        x: Math.max(0, Math.min(window.innerWidth - 120, this.pos.x)),
        y: Math.max(0, Math.min(window.innerHeight - 40, this.pos.y))
      };
      this.size = {
        w: Math.min(this.size.w, Math.max(300, window.innerWidth - 20)),
        h: Math.min(this.size.h, Math.max(320, window.innerHeight - 20))
      };
    },

    panelStyle: function() {
      if (this.fullscreen) {
        return 'position:fixed;inset:12px;width:auto;height:auto;max-height:none;border-radius:14px;z-index:9600';
      }
      if (this.moved) {
        return 'position:fixed;left:' + this.pos.x + 'px;top:' + this.pos.y + 'px;right:auto;bottom:auto;' +
               'width:' + this.size.w + 'px;height:' + this.size.h + 'px;max-height:none;z-index:9600';
      }
      // default: docked bottom-right, user-set size
      return 'width:' + this.size.w + 'px;height:' + this.size.h + 'px';
    },
    // Drag any widget, and remember where it was left.
    //
    // The launcher and the STOP button were both `position: fixed` with
    // hardcoded corners, so neither could be moved however many times drag
    // was "added" -- the panel header had it, these did not. On a small
    // screen a fixed launcher sits on top of whatever is underneath it, and
    // the user has no way to shift it.
    //
    // Position is stored per widget, because a layout the user arranged and
    // that resets on reload is barely better than one they cannot change.
    makeDraggable: function(el, key) {
      if (!el || el._ofDrag) return;
      el._ofDrag = true;
      var self = this;

      try {
        var saved = JSON.parse(localStorage.getItem(key) || 'null');
        if (saved && typeof saved.x === 'number') self._placeWidget(el, saved.x, saved.y);
      } catch (err) { /* corrupt entry: fall back to the CSS default */ }

      var sx = 0, sy = 0, ox = 0, oy = 0, moved = false;

      function down(e) {
        // Ignore secondary buttons so a right-click menu is still reachable.
        if (e.button !== undefined && e.button !== 0) return;
        var r = el.getBoundingClientRect();
        ox = r.left; oy = r.top;
        sx = e.clientX; sy = e.clientY;
        moved = false;
        document.addEventListener('mousemove', move);
        document.addEventListener('mouseup', up);
      }
      function move(e) {
        var dx = e.clientX - sx, dy = e.clientY - sy;
        // A few pixels of slop, so a click is still a click and not a
        // one-pixel drag that swallows the button press.
        if (!moved && Math.abs(dx) < 4 && Math.abs(dy) < 4) return;
        moved = true;
        el.classList.add('of-dragging');
        self._placeWidget(el, ox + dx, oy + dy);
      }
      function up() {
        document.removeEventListener('mousemove', move);
        document.removeEventListener('mouseup', up);
        el.classList.remove('of-dragging');
        if (!moved) return;
        var r = el.getBoundingClientRect();
        try { localStorage.setItem(key, JSON.stringify({ x: r.left, y: r.top })); } catch (err) {}
        // Swallow the click that follows a real drag, so releasing over the
        // launcher does not also open the panel.
        el.addEventListener('click', function swallow(ev) {
          ev.stopPropagation(); ev.preventDefault();
          el.removeEventListener('click', swallow, true);
        }, true);
      }
      el.addEventListener('mousedown', down);
    },

    // Keep a dragged widget fully on screen: dropped half outside, it becomes
    // unclickable and there is no way to get it back.
    _placeWidget: function(el, x, y) {
      var w = el.offsetWidth || 56, h = el.offsetHeight || 56;
      x = Math.max(0, Math.min(x, window.innerWidth - w));
      y = Math.max(0, Math.min(y, window.innerHeight - h));
      el.style.left = x + 'px';
      el.style.top = y + 'px';
      el.style.right = 'auto';
      el.style.bottom = 'auto';
    },

    initDraggableWidgets: function() {
      var self = this;
      // Deferred: these render inside x-show blocks that may not exist yet.
      setTimeout(function () {
        self.makeDraggable(document.querySelector('.freeco-dock'), 'freeco.pos.dock');
        self.makeDraggable(document.querySelector('.freeco-estop'), 'freeco.pos.estop');
      }, 300);
    },

    startDrag: function(e) {
      if (this.fullscreen) return;
      // Switch to free positioning anchored at the current on-screen spot.
      var panel = e.currentTarget.closest('.freeco-panel');
      var r = panel.getBoundingClientRect();
      this.moved = true; this.pos = { x: r.left, y: r.top };
      var startX = e.clientX, startY = e.clientY, ox = this.pos.x, oy = this.pos.y, self = this;
      this._drag = function(ev) {
        self.pos = {
          x: Math.max(0, Math.min(window.innerWidth - 120, ox + ev.clientX - startX)),
          y: Math.max(0, Math.min(window.innerHeight - 40, oy + ev.clientY - startY))
        };
      };
      var up = function() {
        window.removeEventListener('mousemove', self._drag);
        window.removeEventListener('mouseup', up);
        self._saveGeometry();
      };
      window.addEventListener('mousemove', this._drag);
      window.addEventListener('mouseup', up);
      e.preventDefault();
    },
    // Widen from the left edge: the panel is anchored bottom-right, so growing
    // leftwards means increasing width without moving the right edge.
    startResizeLeft: function(e) {
      if (this.fullscreen) return;
      var startX = e.clientX, ow = this.size.w, self = this;
      var ox = this.moved ? this.pos.x : null;
      var move = function(ev) {
        var dx = startX - ev.clientX;
        self.size = { w: Math.max(300, Math.min(window.innerWidth - 20, ow + dx)), h: self.size.h };
        if (ox !== null) self.pos = { x: Math.max(0, ox - dx), y: self.pos.y };
      };
      var up = function() {
        window.removeEventListener('mousemove', move);
        window.removeEventListener('mouseup', up);
        self._saveGeometry();
      };
      window.addEventListener('mousemove', move);
      window.addEventListener('mouseup', up);
      e.preventDefault();
    },

    startResize: function(e) {
      if (this.fullscreen) return;
      var startX = e.clientX, startY = e.clientY, ow = this.size.w, oh = this.size.h, self = this;
      var move = function(ev) {
        self.size = {
          w: Math.max(300, Math.min(window.innerWidth - 20, ow + ev.clientX - startX)),
          h: Math.max(320, Math.min(window.innerHeight - 20, oh + ev.clientY - startY))
        };
      };
      var up = function() {
        window.removeEventListener('mousemove', move);
        window.removeEventListener('mouseup', up);
        self._saveGeometry();
      };
      window.addEventListener('mousemove', move);
      window.addEventListener('mouseup', up);
      e.preventDefault();
    },

    // ---- Attach: file, folder, photo ----
    pickFile: function() { this.showAttach = false; var el = document.getElementById('freeco-file'); if (el) el.click(); },
    pickFolder: function() { this.showAttach = false; var el = document.getElementById('freeco-folder'); if (el) el.click(); },
    takePhoto: function() { this.showAttach = false; var el = document.getElementById('freeco-photo'); if (el) el.click(); },

    handleFiles: async function(fileList) {
      var files = Array.prototype.slice.call(fileList || []);
      if (!files.length) return;
      if (!this.agent) { this._resolveAgent(); if (!this.agent) await this._ensureConcierge(); }
      if (!this.agent) { FreecoToast.error('Set up an agent first, then attach files.'); return; }
      this.attaching = true;
      for (var i = 0; i < files.length; i++) {
        var f = files[i];
        // Guard against a whole huge folder — cap per file at 25 MB.
        if (f.size > 25 * 1048576) {
          this.messages.push({ id: ++mId, role: 'system', ts: Date.now(), html: this._escape(f.name + ' is too large (over 25 MB), skipped.') });
          continue;
        }
        try {
          var up = await FreecoAPI.upload(this.agent.id, f);
          this.attachments.push({ name: up.filename || f.name, kind: (f.type || '').split('/')[0] || 'file' });
        } catch (e) {
          this.messages.push({ id: ++mId, role: 'system', ts: Date.now(), html: 'Could not attach ' + this._escape(f.name) + ': ' + this._escape(e.message || 'error') });
        }
      }
      this.attaching = false;
      this._scroll();
    },
    removeAttachment: function(name) {
      this.attachments = this.attachments.filter(function(a) { return a.name !== name; });
    },

    onKey: function(e) {
      if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); this.send(); }
    },

    _scroll: function() {
      this.$nextTick(function() {
        var el = document.getElementById('freeco-thread');
        if (el) el.scrollTop = el.scrollHeight;
      });
    },
    _escape: function(s) {
      return String(s == null ? '' : s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
    },
    _md: function(s) {
      try {
        if (window.marked) {
          var html = window.marked.parse(String(s));
          if (window.DOMPurify) {
            html = DOMPurify.sanitize(html, { USE_PROFILES: { html: true } });
          } else {
            html = '<p>[markdown rendering unavailable: sanitizer not loaded]</p>';
          }
          return html;
        }
      } catch (e) { /* fall through */ }
      return '<p>' + this._escape(s).replace(/\n/g, '<br>') + '</p>';
    }
  };
}
