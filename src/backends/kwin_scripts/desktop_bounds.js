var screens = [];
var rawScreens = workspace.screens || [];
for (var i = 0; i < rawScreens.length; i++) {
  var s = rawScreens[i];
  if (!s || !s.geometry) continue;
  screens.push({
    x: s.geometry.x,
    y: s.geometry.y,
    width: s.geometry.width,
    height: s.geometry.height
  });
}

var vg = workspace.virtualScreenGeometry;
var virtualScreenGeometry = vg
  ? { x: vg.x, y: vg.y, width: vg.width, height: vg.height }
  : null;

callDBus(
  __SVC,
  __PATH,
  __IFACE,
  "Reply",
  __TOKEN,
  JSON.stringify({
    screens: screens,
    virtualScreenGeometry: virtualScreenGeometry
  })
);
