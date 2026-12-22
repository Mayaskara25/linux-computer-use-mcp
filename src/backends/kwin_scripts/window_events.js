function isEventAppWindow(w, allowDeleted) {
  if (!w) return false;
  if (!allowDeleted && (w.deleted || !w.managed)) return false;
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
  return true;
}

function serializeEventWindow(w) {
  var desks = [];
  var wd = w.desktops || [];
  for (var j = 0; j < wd.length; j++) {
    var d = wd[j];
    if (d && typeof d.x11DesktopNumber === "number" && d.x11DesktopNumber > 0) {
      desks.push(d.x11DesktopNumber);
    }
  }
  return JSON.stringify({
    id: String(w.internalId || ""),
    resourceClass: String(w.resourceClass || ""),
    caption: String(w.caption || ""),
    desktops: desks,
    onAllDesktops: Boolean(w.onAllDesktops)
  });
}

function emitWindowEvent(kind, w, allowDeleted) {
  if (!isEventAppWindow(w, allowDeleted)) return;
  callDBus(__SVC, __PATH, __IFACE, "Event", kind, serializeEventWindow(w));
}

workspace.windowAdded.connect(function(w) {
  if (w && String(w.resourceClass) === "linux-desktop-mcp" && w.excludeFromCapture === false) {
    w.excludeFromCapture = true;
  }
  emitWindowEvent("opened", w, false);
});

workspace.windowRemoved.connect(function(w) {
  emitWindowEvent("closed", w, true);
});

workspace.windowActivated.connect(function(w) {
  emitWindowEvent("focused", w, false);
});
