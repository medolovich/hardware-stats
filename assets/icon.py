"""Draws app.ico: a thermometer. Run by hand after changing it (needs Pillow)."""
from pathlib import Path
from PIL import Image, ImageDraw

S = 1024
img = Image.new("RGBA", (S, S))
d = ImageDraw.Draw(img)


def thermometer(grow, top, color):
    d.rounded_rectangle((512 - 130 - grow, top - grow, 512 + 130 + grow, 800), 130 + grow, color)
    d.ellipse((512 - 230 - grow, 760 - 230 - grow, 512 + 230 + grow, 760 + 230 + grow), color)


thermometer(0, 34, "#1c1c1c")
thermometer(-60, 34, "#ffffff")
d.rounded_rectangle((512 - 48, 330, 512 + 48, 800), 48, "#f0442e")
d.ellipse((512 - 150, 760 - 150, 512 + 150, 760 + 150), "#f0442e")

sizes = [16, 20, 24, 32, 48, 256]
frames = [img.resize((n, n), Image.LANCZOS) for n in sizes]
frames[-1].save(Path(__file__).with_name("app.ico"), sizes=[(n, n) for n in sizes], append_images=frames[:-1])
