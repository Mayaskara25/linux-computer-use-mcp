function isAppWindow(w) {
  if (!w || w.deleted || !w.managed) return false;
  if (
    w.specialWindow ||
    w.desktopWindow ||
    w.dock ||
    w.splash ||
    w.notification ||
    w.criticalNotification ||
    w.onScreenDisplay ||
    w.toolbar ||
    w.menu ||
    w.popupWindow
  ) {
    return false;
  }
  var cls = String(w.resourceClass || "");
  var name = String(w.resourceName || "");
  if (cls === "linux-desktop-mcp" || (!cls && name === "linux-desktop-mcp")) {
    return false;
  }
  var g = w.frameGeometry;
  if (!g || g.width <= 0 || g.height <= 0) {
    return false;
  }
  return true;
}

var activeId = workspace.activeWindow ? String(workspace.activeWindow.internalId) : "";
var raw = workspace.windowList() || [];
var out = [];

for (var i = 0; i < raw.length; i++) {
  var w = raw[i];
  // Our own border, badge and cards are for the user: keep them out of screenshots, where a badge
  // could cover what the agent has to read. (Property of KWin 6.6+; ignored before that.)
  if (w && String(w.resourceClass) === "linux-desktop-mcp" && w.excludeFromCapture === false) {
    w.excludeFromCapture = true;
  }
  if (!isAppWindow(w)) continue;
  // The content area, without KWin's titlebar and borders: AT-SPI positions are relative to it, so
  // the frame's origin would put every element click one titlebar too high.
  var g = w.clientGeometry;
  if (!g || g.width <= 0 || g.height <= 0) g = w.frameGeometry;
  var desks = [];
  var wd = w.desktops || [];
  for (var j = 0; j < wd.length; j++) {
    var d = wd[j];
    if (d && typeof d.x11DesktopNumber === "number" && d.x11DesktopNumber > 0) {
      desks.push(d.x11DesktopNumber);
    }
  }
  out.push({
    id: String(w.internalId),
    pid: typeof w.pid === "number" ? w.pid : null,
    resourceClass: String(w.resourceClass || ""),
    resourceName: String(w.resourceName || ""),
    caption: String(w.caption || ""),
    x: g.x,
    y: g.y,
    width: g.width,
    height: g.height,
    desktops: desks,
    onAllDesktops: Boolean(w.onAllDesktops),
    focused: activeId.length > 0 && String(w.internalId) === activeId
  });
}

callDBus(__SVC, __PATH, __IFACE, "Reply", __TOKEN, JSON.stringify(out));
