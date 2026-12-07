// The Bridge's terminal pane: xterm.js on /term (a pty attached to Claude's tmux session).
// Keystrokes only reach Claude while a human is on the real keyboard or mouse (the host
// checks that, not this page); everything else is dropped there.
(() => {
  const state = document.getElementById("term-state");
  const term = new Terminal({ fontFamily: "monospace", fontSize: 14, cursorBlink: true, scrollback: 5000 });
  const fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(document.getElementById("terminal"));

  let ws = null;
  const setState = (text, up) => { state.textContent = text; state.dataset.state = up ? "up" : "down"; };
  const sendSize = () => {
    fit.fit();
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ resize: [term.cols, term.rows] }));
  };

  function connect() {
    ws = new WebSocket(`wss://${location.host}/term`);
    ws.binaryType = "arraybuffer";
    ws.onopen = () => { setState("connected", true); sendSize(); };
    ws.onmessage = (e) => term.write(typeof e.data === "string" ? e.data : new Uint8Array(e.data));
    ws.onclose = () => { setState("disconnected, retrying", false); setTimeout(connect, 2000); };
  }
  term.onData((d) => { if (ws && ws.readyState === WebSocket.OPEN) ws.send(d); });
  window.addEventListener("resize", sendSize);
  connect();
})();
