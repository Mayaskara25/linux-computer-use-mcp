var raw = workspace.windowList() || [];
var target = null;
for (var i = 0; i < raw.length; i++) {
  var w = raw[i];
  if (w && !w.deleted && String(w.internalId) === __WIN_ID) {
    target = w;
    break;
  }
}

if (!target) {
  callDBus(
    __SVC,
    __PATH,
    __IFACE,
    "Reply",
    __TOKEN,
    JSON.stringify({ ok: false, error: "Window not found: " + __WIN_ID })
  );
} else {
  if (target.minimized) {
    target.minimized = false;
  }
  workspace.activeWindow = target;
  callDBus(__SVC, __PATH, __IFACE, "Reply", __TOKEN, JSON.stringify({ ok: true }));
}
