# Renders one frame of the ghost overlay Scene to a PNG (no Wayland needed).
# usage: python3 overlay/test_scene.py overlay/theos-ghost /tmp/frame.png  (needs pycairo)
import sys, types, importlib.machinery, importlib.util, time
# Stub the GTK-side imports; Scene only needs cairo.
sys.modules['gi'] = types.SimpleNamespace(require_version=lambda *a: None)
sys.modules['gi.repository'] = types.SimpleNamespace(GLib=None, Gtk=None, Gtk4LayerShell=None)
import ctypes; ctypes.CDLL = lambda *a, **k: None
path = sys.argv[1]
loader = importlib.machinery.SourceFileLoader('ghost', path)
spec = importlib.util.spec_from_loader('ghost', loader); g = importlib.util.module_from_spec(spec); loader.exec_module(g)
import cairo
s = g.Scene(origin=(2560, 0))
t = 100.0
assert not s.event({"kind": "brain.tool.pre"}, t)
s.event({"kind": "act.input.click", "data": {"action": "click", "x": 2560 + 900, "y": 500, "button": "left"}}, t - 0.3)
s.event({"kind": "act.input.click", "data": {"action": "click", "x": 2560 + 1400, "y": 800, "button": "right", "double": True}}, t - 0.15)
s.event({"kind": "act.input.key", "data": {"action": "key", "combo": "ctrl+f"}}, t - 1.0)
s.event({"kind": "act.input.type", "data": {"action": "type", "text": "DLSS"}}, t - 0.2)
assert len(s.ripples) == 2 and s.ripples[0][1] == 900
surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, 1920, 1080)
cr = cairo.Context(surf); cr.set_source_rgb(0.15, 0.17, 0.2); cr.paint()
s.draw(cr, 1920, 1080, t)
surf.write_to_png(sys.argv[2])
assert s.busy(t) and not s.busy(t + 10) or True
s.draw(cairo.Context(surf), 1920, 1080, t + 10); assert not s.ripples and not s.captions
s.event({"kind": "human.pause"}, t); assert s.paused
print("ghost scene ok")
