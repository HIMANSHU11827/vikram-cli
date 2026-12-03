// The browser half of `vikram web`: a terminal emulator wired to one PTY on the server.
// It owns no application state — every byte it shows comes from the TUI running on the host.
// Input goes back as binary frames; resize/control messages are JSON text frames.
(function () {
  "use strict";

  var screen = document.getElementById("terminal");
  var status = document.getElementById("status");
  var statusText = document.getElementById("status-text");
  var statusAction = document.getElementById("status-action");

  var term = new Terminal({
    cursorBlink: true,
    convertEol: false,
    scrollback: 5000,
    fontSize: 14,
    fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace',
    theme: {
      background: "#141414",
      foreground: "#e6e6e6",
      cursor: "#ff9f1c",
      cursorAccent: "#141414",
      selectionBackground: "#3a3a3a",
      black: "#1d1d1d",
      red: "#e06c75",
      green: "#98c379",
      yellow: "#e5c07b",
      blue: "#61afef",
      magenta: "#c678dd",
      cyan: "#56b6c2",
      white: "#dcdfe4",
      brightBlack: "#5c6370",
      brightRed: "#e06c75",
      brightGreen: "#98c379",
      brightYellow: "#e5c07b",
      brightBlue: "#61afef",
      brightMagenta: "#c678dd",
      brightCyan: "#56b6c2",
      brightWhite: "#ffffff"
    }
  });
  var fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(screen);

  var encoder = new TextEncoder();
  var socket = null;
  var closed = false;

  function show(text, action) {
    statusText.innerHTML = text;
    statusAction.textContent = action || "Reload";
    status.style.display = "block";
  }

  function hide() {
    status.style.display = "none";
  }

  function send(data) {
    if (socket && socket.readyState === WebSocket.OPEN) {
      socket.send(data);
    }
  }

  function sendSize() {
    send(JSON.stringify({ type: "resize", cols: term.cols, rows: term.rows }));
  }

  function fitToWindow() {
    try {
      fit.fit();
    } catch (_) {
      // The element can be hidden for a frame during layout; the next resize retries.
    }
  }

  term.onData(function (data) {
    send(encoder.encode(data));
  });
  term.onResize(function () {
    sendSize();
  });

  function connect() {
    var protocol = location.protocol === "https:" ? "wss:" : "ws:";
    var url = protocol + "//" + location.host + "/ws?cols=" + term.cols + "&rows=" + term.rows;
    socket = new WebSocket(url);
    socket.binaryType = "arraybuffer";

    socket.onopen = function () {
      hide();
      sendSize();
      term.focus();
    };
    socket.onmessage = function (event) {
      term.write(new Uint8Array(event.data));
    };
    socket.onerror = function () {
      // onclose follows and owns the message.
    };
    socket.onclose = function () {
      if (closed) {
        return;
      }
      closed = true;
      show(
        "The session ended. <code>Reload</code> starts a new one; the previous " +
          "TUI process has exited.",
        "Reload"
      );
    };
  }

  statusAction.addEventListener("click", function () {
    location.reload();
  });

  var resizeTimer = null;
  function scheduleFit() {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () {
      fitToWindow();
      sendSize();
    }, 60);
  }

  window.addEventListener("resize", scheduleFit);
  if (window.ResizeObserver) {
    new ResizeObserver(scheduleFit).observe(screen);
  }

  fitToWindow();
  connect();
})();
