# Generative art with a fixed seed, so every run draws the same picture.
random.seed(7)
W, H = 400, 400
cells = []
for row in range(10):
    for col in range(10):
        hue = (row * 10 + col) / 100
        r, g, b = (int(c * 255) for c in colorsys.hsv_to_rgb(hue, 0.6, 0.9))
        size = random.uniform(8, 18)
        cx, cy = col * 40 + 20, row * 40 + 20
        cells.append(f'<circle cx="{cx}" cy="{cy}" r="{size:.1f}" fill="rgb({r},{g},{b})"/>')
svg(
    f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}">'
    '<rect width="100%" height="100%" fill="#222"/>' + "".join(cells) + "</svg>"
)
