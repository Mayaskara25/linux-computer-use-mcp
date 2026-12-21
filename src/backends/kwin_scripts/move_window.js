var raw = workspace.windowList() || [];
var target = null;
for (var i = 0; i < raw.length; i++) {
  var w = raw[i];
  if (w && !w.deleted && String(w.internalId) === __WIN_ID) {
    target = w;
    break;
  }
}

var desktops = workspace.desktops || [];
var dest = null;
var wsLower = __WORKSPACE.toLowerCase();
for (var j = 0; j < desktops.length; j++) {
  var d = desktops[j];
  if (!d) continue;
  if (
    String(d.x11DesktopNumber) === __WORKSPACE ||
    String(d.id || "") === __WORKSPACE ||
    String(d.name || "").toLowerCase() === wsLower
  ) {
    dest = d;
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
} else if (!dest) {
  callDBus(
    __SVC,
    __PATH,
    __IFACE,
    "Reply",
    __TOKEN,
    JSON.stringify({ ok: false, error: "Virtual desktop not found: " + __WORKSPACE })
  );
} else {
  target.desktops = [dest];
  callDBus(__SVC, __PATH, __IFACE, "Reply", __TOKEN, JSON.stringify({ ok: true }));
}
