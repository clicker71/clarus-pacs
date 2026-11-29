"""Stand-in for the MONAI Bundle: a model-free spleen-shaped segmenter.

This file exists so the daemon can be exercised end to end without torch, a
GPU or a downloaded bundle. It is NOT the demo's model: a site points
`monai_worker.SEGMENTER_MODULE` at its own module (or edits `segmenter()` to
import the bundle directly) and this stub stops being used.

The fake is the smallest one that exercises the whole contract: it returns a
mask of the volume's own shape, which the daemon then packs per frame. That
is what makes the fixture's golden `result.seg.json` reproducible.

`numpy` is the only dependency, and it is already on the path of any machine
that could run the real bundle.
"""

import numpy

# The slice means the stub paints differently, and the row it paints them
# into, as column offsets from the inner region's first column. Keyed by exact
# value, so the choice is a dictionary lookup and no arithmetic decides which
# mask a slice gets: the fixture's slices are plates at 7, 13 and 19, and every
# other input gets one pixel. Three DISTINCT masks are what lets the roundtrip
# gate see a mask attached to the wrong frame, and painting one row keeps the
# three patterns distinct after bit packing.
MARKER_COLUMNS = {7.0: (0,), 13.0: (0, 1), 19.0: (0, 1, 2)}


class Segmenter(object):
    """One model, loaded once and reused."""

    _shared = None

    @classmethod
    def shared(cls):
        if cls._shared is None:
            cls._shared = cls()
        return cls._shared

    def segment(self, volume, affine):
        """Return a `uint8` mask of the same shape as `volume`.

        The shape is what the daemon validates; the CONTENT is where the
        stub and the bundle differ, and a real bundle replaces this method
        wholesale. The mask marks the middle half of every axis for the
        same reason a threshold does: a region rather than noise, so a
        viewer shows something recognisable.

        The mask paints the FIRST row of the middle quarter of the image, and
        WHICH pixels it paints comes from the slice's own mean value, so
        different input gives a different mask. A constant region would make
        every slice identical and let a mask/frame mix-up pass unnoticed -
        exactly the bug class the demo's own gate has to see.

        The pattern is a dictionary lookup on the exact mean: the fixture's
        slices are plates at three known values, each with its own column
        offsets, so one slice paints one pixel, the next two and the third
        three. Nothing is derived from the mean - not a remainder, not a
        comparison - because the mask a slice gets must be a property of the
        fixture alone, and one row keeps the three patterns distinct once the
        frame is bit-packed.
        """
        del affine
        z, rows, columns = volume.shape
        inner_rows = slice(rows // 4, (3 * rows) // 4)
        inner_columns = slice(columns // 4, (3 * columns) // 4)
        mask = numpy.zeros((z, rows, columns), dtype=numpy.uint8)
        for k in range(z):
            mean = float(volume[k].astype(numpy.float64).mean())
            offsets = MARKER_COLUMNS.get(mean, (0,))
            for offset in offsets:
                mask[k, inner_rows.start, inner_columns.start + offset] = 1
        return mask
