#!/usr/bin/env python3
"""The Android splash screen icon: the back tape tilts into place, the reels turn.

Usage: splash.py <icon.svg> <res dir>

Android shows the icon in a 240 dp square, masked to the middle 160 dp circle.
Each frame stacks the still icon with crops of what moves: the back tape while
it tilts, then the two reels. The frames share one large bitmap.
"""
import os
import subprocess
import sys

from PIL import Image, ImageChops

ICON_PX = 460  # the icon inside the canvas
CANVAS_PX = 960  # 240 dp at xxxhdpi
FRAMES = 36  # a full turn of the reels, 10 degrees per frame
FRAME_MS = 33
HOLD_FRAMES = 12  # 0.4 s square, past the launch zoom that hid a quicker tilt
TILT_FRAMES = 18  # 0.6 s of tilting
TILT = 12.6  # degrees the back tape is drawn turned, which it starts without
TOTAL_FRAMES = 150  # five seconds, longer than a splash lasts, then it rests

# Each reel hub is a gear-shaped hole, as clip paths, and the shading seen through it.
REELS = (
    (('m 39.027344 65.089844', 'm 46 74 c', 'm 38 65 c', 'm 36.949219 66.144531'), 38),
    (('m 91.027344 65.089844', 'm 98 74 c', 'm 90 65 c', 'm 88.949219 66.144531'), 90),
)


def render(svg, angle, straighten=0.0):
    for starts, cx in REELS:
        for start in starts:
            assert '<path d="' + start in svg, start
            svg = svg.replace('<path d="' + start, '<path transform="rotate(%g %g 71)" d="%s' % (angle, cx, start))
    # The back tape: every shape before the front tape's lower edge.
    first, front = svg.index('<path d="m 103.601562 23.976562'), svg.index('<path d="m 112 92 h -96')
    svg = svg[:first] + '<g transform="rotate(%g 64 72)">' % straighten + svg[first:front] + '</g>\n    ' + svg[front:]
    png = subprocess.run(['rsvg-convert', '-w', str(ICON_PX), '-h', str(ICON_PX)], input=svg.encode(), capture_output=True, check=True).stdout
    from io import BytesIO
    return Image.open(BytesIO(png)).convert('RGBA')


def changed(still, frames):
    """The box around every pixel any of `frames` changes."""
    union = None
    for frame in frames:
        box = ImageChops.difference(still.convert('RGB'), frame.convert('RGB')).getbbox()
        if box:
            union = box if union is None else (min(union[0], box[0]), min(union[1], box[1]), max(union[2], box[2]), max(union[3], box[3]))
    return union


def main():
    svg = open(sys.argv[1]).read()
    res = sys.argv[2]
    out = os.path.join(res, 'drawable-xxxhdpi')
    drawable = os.path.join(res, 'drawable')
    os.makedirs(out, exist_ok=True)
    os.makedirs(drawable, exist_ok=True)
    # Frames of an earlier layout would linger in the generated project.
    for folder in (out, drawable):
        for name in os.listdir(folder):
            if name.startswith('splash_'):
                os.remove(os.path.join(folder, name))
    offset = (CANVAS_PX - ICON_PX) // 2

    def inset_item(name, box):
        # Insets as fractions of the icon: Android scales the icon to its own size, and dp offsets do not follow.
        sides = (offset + box[0], offset + box[1], CANVAS_PX - offset - box[2], CANVAS_PX - offset - box[3])
        insets = tuple('%g%%' % (100 * px / CANVAS_PX) for px in sides)
        return '    <item><inset android:drawable="@drawable/%s" android:insetLeft="%s" android:insetTop="%s" android:insetRight="%s" android:insetBottom="%s"/></item>' % ((name,) + insets)

    # Clockwise, the way a reel turns as the tape plays.
    spins = [render(svg, i * 360 / FRAMES) for i in range(FRAMES)]
    still = spins[0]
    canvas = Image.new('RGBA', (CANVAS_PX, CANVAS_PX), (0, 0, 0, 0))
    canvas.paste(still, (offset, offset), still)
    canvas.save(os.path.join(out, 'splash_icon.png'))

    # The reels, split at the middle into a left and a right patch.
    union = changed(still, spins[1:])
    middle = ICON_PX // 2
    reel_boxes = [(union[0], union[1], middle, union[3]), (middle, union[1], union[2], union[3])]
    reel_items = []
    for i, frame in enumerate(spins):
        items = []
        for side, box in zip('lr', reel_boxes):
            name = 'splash_reel_%s%02d' % (side, i)
            frame.crop(box).save(os.path.join(out, name + '.png'))
            items.append(inset_item(name, box))
        reel_items.append(items)

    # The back tape starts square behind the front one and eases out to its tilt.
    eases = [0.0] * HOLD_FRAMES + [1 - (1 - (i + 1) / TILT_FRAMES) ** 3 for i in range(TILT_FRAMES)]
    renders = {}
    tilts = [renders.setdefault(e, render(svg, 0, TILT * (1 - e))) for e in eases]
    # A tilt frame shows its whole icon: laid over the still one, the tilted back tape showed through the gaps.
    tilt_box = changed(still, tilts)
    if tilt_box:
        boxes = [tilt_box, still.getbbox()] + [frame.getbbox() for frame in renders.values()]
        tilt_box = (min(b[0] for b in boxes), min(b[1] for b in boxes), max(b[2] for b in boxes), max(b[3] for b in boxes))

    def write_frame(name, layers, base=True):
        base_item = '    <item android:drawable="@drawable/splash_icon"/>\n' if base else ''
        with open(os.path.join(drawable, name + '.xml'), 'w') as f:
            f.write('<layer-list xmlns:android="http://schemas.android.com/apk/res/android">\n%s%s\n</layer-list>\n' % (base_item, '\n'.join(layers)))

    for i in range(FRAMES):
        write_frame('splash_spin_%02d' % i, reel_items[i])
    sequence = []
    for i, frame in enumerate(tilts):
        name = 'splash_tilt_%02d' % i
        if tilt_box:
            frame.crop(tilt_box).save(os.path.join(out, name + '.png'))
        write_frame('splash_frame_tilt_%02d' % i, ([inset_item(name, tilt_box)] if tilt_box else []) + reel_items[i % FRAMES], base=not tilt_box)
        sequence.append('splash_frame_tilt_%02d' % i)
    sequence += ['splash_spin_%02d' % (i % FRAMES) for i in range(len(tilts), TOTAL_FRAMES)]
    items = ['  <item android:drawable="@drawable/%s" android:duration="%d"/>' % (name, FRAME_MS) for name in sequence]
    with open(os.path.join(drawable, 'splash_animated.xml'), 'w') as f:
        f.write('<animation-list xmlns:android="http://schemas.android.com/apk/res/android" android:oneshot="true">\n%s\n</animation-list>\n' % '\n'.join(items))


if __name__ == '__main__':
    main()
