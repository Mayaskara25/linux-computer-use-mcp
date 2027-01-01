var raw = workspace.windowList() || [];
var target = null;
for (var i = 0; i < raw.length; i++) {
  var w = raw[i];
  if (w && !w.deleted && String(w.internalId) === __WIN_ID) {
    target = w;
    break;
  }
}

function reply(result) {
  callDBus(__SVC, __PATH, __IFACE, "Reply", __TOKEN, JSON.stringify(result));
}

if (!target) {
  reply({ ok: false, error: "Window not found: " + __WIN_ID });
} else if (target.fullScreen) {
  reply({ ok: false, error: "The window is fullscreen: it was not changed" });
} else {
  // The requested rectangle is of the content area, as the window list reports it.
  var f = target.frameGeometry;
  var c = target.clientGeometry;
  if (!c || c.width <= 0 || c.height <= 0) c = f;
  target.frameGeometry = {
    x: __X === "" ? f.x : Number(__X) - (c.x - f.x),
    y: __Y === "" ? f.y : Number(__Y) - (c.y - f.y),
    width: __W === "" ? f.width : Number(__W) + (f.width - c.width),
    height: __H === "" ? f.height : Number(__H) + (f.height - c.height),
  };
  reply({ ok: true });
}
