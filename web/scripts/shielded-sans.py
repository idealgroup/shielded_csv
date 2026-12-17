# Builds client/fonts/shielded-sans-{400,500,600,700}.woff2 from Quicksand's
# variable font (npm @fontsource-variable/quicksand 5.3.0,
# files/quicksand-latin-wght-normal.woff2):
#
#   nix shell --impure --expr 'with import <nixpkgs> {}; python3.withPackages (p: [ p.fonttools p.brotli p.skia-pathops ])' \
#     -c python3 scripts/shielded-sans.py quicksand-latin-wght-normal.woff2 client/fonts
#
# Quicksand (OFL) cut into static weights, with a ₿ drawn from its own B and
# renamed "Shielded Sans" (the OFL reserves the name Quicksand for unmodified copies).
import sys
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.recordingPen import DecomposingRecordingPen
from fontTools.pens.cu2quPen import Cu2QuPen
import pathops

src, out = sys.argv[1], sys.argv[2]
FAMILY = "Shielded Sans"
for weight, style in ((400, "Regular"), (500, "Medium"), (600, "SemiBold"), (700, "Bold")):
    font = instancer.instantiateVariableFont(TTFont(src), {"wght": weight})
    cmap = font.getBestCmap()
    # Tabular figures by default: every digit as wide as the widest, its
    # outline centred in it, so amounts keep their width as they change.
    glyf, hmtx = font["glyf"], font["hmtx"]
    digits = [cmap[ord(c)] for c in "0123456789"]
    widest = max(hmtx[d][0] for d in digits)
    for d in digits:
        advance, lsb = hmtx[d]
        shift = (widest - advance) // 2
        glyph = glyf[d]
        if glyph.isComposite():
            for component in glyph.components:
                component.x += shift
        elif glyph.numberOfContours:
            glyph.coordinates.translate((shift, 0))
        glyph.recalcBounds(glyf)
        hmtx[d] = (widest, lsb + shift)
    gs = font.getGlyphSet()
    B, I = cmap[ord("B")], cmap[ord("I")]
    bounds = BoundsPen(gs); gs[I].draw(bounds); stem = bounds.bounds[2] - bounds.bounds[0]
    bounds = BoundsPen(gs); gs[B].draw(bounds); x0, y0, x1, y1 = bounds.bounds
    rec = DecomposingRecordingPen(gs); gs[B].draw(rec)
    # Drawn into one path and united, so the strokes and the B make a single
    # outline with no overlap left to render.
    path = pathops.Path(); pen = path.getPen(); rec.replay(pen)
    # Two strokes through the top and the bottom of the B, as wide as its
    # stem, with round ends like Quicksand's.
    h = stem * 0.42
    ext = (y1 - y0) * 0.15
    for cx in (x0 + (x1 - x0) * 0.36, x0 + (x1 - x0) * 0.64):
        l, r = cx - h, cx + h
        # top: from inside the bowl's top up past it
        # ending halfway into the B's bar (thinner than its stems), so
        # nothing shows inside the bowls
        a, t = y1 - stem * 0.5, y1 + ext
        pen.moveTo((l, a)); pen.lineTo((l, t - h)); pen.qCurveTo((l, t), (cx, t)); pen.qCurveTo((r, t), (r, t - h)); pen.lineTo((r, a)); pen.closePath()
        # bottom: from below the baseline up into the bottom bar
        bt, bb = y0 + stem * 0.5, y0 - ext
        pen.moveTo((l, bb + h)); pen.lineTo((l, bt)); pen.lineTo((r, bt)); pen.lineTo((r, bb + h)); pen.qCurveTo((r, bb), (cx, bb)); pen.qCurveTo((l, bb), (l, bb + h)); pen.closePath()
    united = pathops.simplify(path, fix_winding=True, keep_starting_points=False)
    tt = TTGlyphPen(None)
    united.draw(Cu2QuPen(tt, max_err=1.0, reverse_direction=True))
    glyph = tt.glyph()
    name = "bitcoin"
    font["glyf"][name] = glyph
    font["hmtx"][name] = font["hmtx"][B]
    if name not in font.getGlyphOrder():
        font.setGlyphOrder(font.getGlyphOrder() + [name])
    for table in font["cmap"].tables:
        if table.isUnicode():
            table.cmap[0x20BF] = name
    names = font["name"]
    for rec in list(names.names):
        if rec.nameID in (1, 2, 3, 4, 6, 16, 17):
            names.removeNames(nameID=rec.nameID)
    full = f"{FAMILY} {style}"
    for nid, value in ((1, FAMILY), (2, "Regular"), (3, f"{full}; based on Quicksand"), (4, full), (6, full.replace(" ", "")), (16, FAMILY), (17, style)):
        names.setName(value, nid, 3, 1, 0x409)
    font["OS/2"].usWeightClass = weight
    font.flavor = "woff2"
    font.save(f"{out}/shielded-sans-{weight}.woff2")
    print(weight, round(stem), "ok")
