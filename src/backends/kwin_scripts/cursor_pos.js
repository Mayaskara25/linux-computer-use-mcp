var p = workspace.cursorPos;
var out = p ? { x: p.x, y: p.y } : null;
callDBus(__SVC, __PATH, __IFACE, "Reply", __TOKEN, JSON.stringify(out));
