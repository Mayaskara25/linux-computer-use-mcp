var seen = {};
var desktops = [];

function addDesktop(d) {
  if (!d || typeof d.x11DesktopNumber !== "number" || d.x11DesktopNumber <= 0) {
    return;
  }
  var n = d.x11DesktopNumber;
  if (!seen[n]) {
    seen[n] = true;
    desktops.push(n);
  }
}

if (typeof workspace.currentDesktopForScreen === "function" && workspace.screens) {
  var rawScreens = workspace.screens;
  for (var i = 0; i < rawScreens.length; i++) {
    addDesktop(workspace.currentDesktopForScreen(rawScreens[i]));
  }
}

if (desktops.length === 0 && workspace.currentDesktop) {
  addDesktop(workspace.currentDesktop);
}

callDBus(__SVC, __PATH, __IFACE, "Reply", __TOKEN, JSON.stringify({ desktops: desktops }));
