#!/usr/bin/env python3
"""Run a MONAI Bundle's own pipeline and return a discrete uint8 mask.

The bundled stub (`monai_bundle_stub.py`) exists so the daemon can be
exercised without torch, a GPU or a downloaded bundle; it never runs the real
model. A real MONAI segmentation bundle resamples the volume to a spacing of
its own (Spacingd 1.5/1.5/2.0 for the spleen bundle), rescales the modality
units into the range the network was trained on (ScaleIntensityRanged
-57..164 -> 0..1) and emits float softmax logits. Skipping any of those three
silently produces a wrong mask: the missing resample leaves the mask on the
bundle's grid, the missing rescale feeds raw HU where the network expects
[0, 1], and the missing argmax leaves float logits where the daemon expects
one unpacked byte per pixel, 0 or 1.

This adapter therefore owns the WHOLE pipeline - the bundle's preprocessing,
inferer and postprocessing, run exactly as the bundle defines them - and
hands the daemon only the finished uint8 mask on the source grid. The daemon's
`reject_mask` is the seam that proves the contract (uint8, 0/1, source grid),
so a float softmax that leaked through would be refused there rather than
written as a mask.

The only transforms skipped are the two I/O transforms at the head of
`preprocessing` (LoadImaged, EnsureChannelFirstd) and the one writer at the
tail of `postprocessing` (SaveImaged): the array and its RAS affine are
already in memory, and SaveImaged writes a .nii.gz the daemon has no use for.
Everything else - Orientationd, Spacingd, ScaleIntensityRanged, EnsureTyped,
the SlidingWindowInferer, Activationsd(softmax), Invertd, AsDiscreted(argmax)
- is the bundle's own, loaded through MONAI's ConfigParser.
"""

import os
import pathlib

# numpy is the daemon's dependency, not monai's: the uint8 cast below needs
# it, and it is on the path of any machine that can run the bundle. monai and
# torch are imported INSIDE `Segmenter.__init__`, never at module top - the
# daemon imports this module by name to read the segment list from
# metadata.json, which must work on a machine that has not installed the
# bundle's runtime venv.
import numpy

# The transforms skipped at the head of preprocessing. LoadImaged reads a file
# from disk, but the volume is already an in-memory array; its default
# `affine_lps_to_ras=True` would also apply the LPS->RAS flip a SECOND time,
# because the affine handed over in `volume.json` is already RAS.
# EnsureChannelFirstd adds the channel dim, which `segment` does itself with
# `volume[None, ...]` - running it would find the channel already present and
# the bundle's inverse pass would see the same input either way.
_SKIP_PREPROCESSING = {"LoadImaged", "EnsureChannelFirstd"}

# The transforms skipped at the tail of postprocessing. SaveImaged writes a
# .nii.gz into the bundle's output_dir; the daemon wants the mask back in
# memory, not a file on disk.
_SKIP_POSTPROCESSING = {"SaveImaged"}


class Segmenter(object):
    """One bundle, loaded once and reused for every task."""

    # The daemon gates the synthetic opt-in and the provenance on THIS marker
    # rather than on the module NAME (see monai_bundle_stub.py): a real bundle
    # adapter is not synthetic, so the daemon labels its masks with this
    # module's name and never requires the synthetic opt-in.
    SYNTHETIC = False

    _shared = None

    @classmethod
    def shared(cls):
        if cls._shared is None:
            cls._shared = cls()
        return cls._shared

    def __init__(self):
        # monai and torch live only in the daemon's runtime venv (clinfer's
        # test environment carries numpy only), so the import is the first
        # statement of the constructor, not module top: `resolve_segments`
        # imports this module by name and must be able to read metadata.json
        # on a machine without monai.
        from monai.bundle import ConfigParser  # noqa: PLC0415
        from monai.data import MetaTensor  # noqa: PLC0415

        # torch is imported here for the same reason as monai: only the
        # daemon's runtime venv carries it, never the clinfer test env.
        import torch  # noqa: PLC0415

        self._meta_tensor = MetaTensor

        bundle_root = pathlib.Path(
            os.environ.get("MONAI_BUNDLE_ROOT", "~/.monai/bundles")
        ).expanduser()
        bundle_name = os.environ.get("MONAI_BUNDLE_NAME", "spleen_ct_segmentation")
        inference = bundle_root / bundle_name / "configs" / "inference.json"
        parser = ConfigParser()
        # `read_config` anchors the bundle root to the file's own location, so
        # the `$@bundle_root`/`$import` macros resolve the way the bundle
        # intends; `parse` then resolves every `@` reference (the inferer's
        # roi_size, the Invertd's `transform=@preprocessing`, the device).
        parser.read_config(str(inference))
        parser.parse()

        # The preprocessing is fetched before the postprocessing, whose
        # Invertd carries `transform=@preprocessing`: ConfigParser returns the
        # SAME preprocessing object for both, so the transforms this adapter
        # applies are the exact instances Invertd later matches and inverts.
        self._network = parser.get_parsed_content("network")
        # The bundle's own `initialize` step would run `checkpointloader` to
        # load the trained weights into the network; this adapter fetches the
        # network directly, so the checkpoint is loaded here. model.pt is the
        # network's state_dict (MONAI UNet keys `model.*`) and every value is
        # a tensor, so the default weights-only load is safe.
        checkpoint = torch.load(
            str(bundle_root / bundle_name / "models" / "model.pt"),
            map_location="cpu",
        )
        self._network.load_state_dict(checkpoint)
        self._network.eval()
        self._preprocessing = parser.get_parsed_content("preprocessing")
        self._inferer = parser.get_parsed_content("inferer")
        self._postprocessing = parser.get_parsed_content("postprocessing")

    @staticmethod
    def _iter_transforms(container):
        # A bundle declares its transforms as a Compose (the model-zoo form);
        # its `.transforms` list is the leaf transforms in run order. A bare
        # list is iterated as-is. Running each transform individually is what
        # lets the two I/O transforms be skipped while keeping the SAME
        # instances Invertd matches against by identity.
        return getattr(container, "transforms", container)

    def segment(self, volume, affine):
        """Return a `uint8` 0/1 mask on the volume's own (source) grid.

        `volume` is the f32 array on the source grid; `affine` is the 4x4 RAS
        affine from `volume.json`. The mask returns through the bundle's own
        inverse pass, so it lands back on the source grid; the cast to uint8
        is the fixed order the daemon relies on - argmax first, uint8 second,
        return third - so `reject_mask` (run after `segment` returns) sees a
        0/1 byte plane, never a float softmax.
        """
        # The channel dim is added here, so EnsureChannelFirstd is skipped;
        # the affine is already RAS, so LoadImaged (whose default
        # affine_lps_to_ras=True would double-flip it) is skipped too.
        data = {"image": self._meta_tensor(volume[None, ...], affine=affine)}
        for transform in self._iter_transforms(self._preprocessing):
            if type(transform).__name__ in _SKIP_PREPROCESSING:
                continue
            data = transform(data)

        # The preprocessing leaves "image" channel-first [C, D, H, W]; the
        # inferer wants a leading batch dim [B, C, D, H, W]. This is the MONAI
        # inference-dict pattern (unsqueeze(0) before the inferer): the
        # adapter runs preprocessing per-sample, so the DataLoader's batch dim
        # is added here instead.
        data["pred"] = self._inferer(data["image"].unsqueeze(0), self._network)
        # The inferer returns [B, C, ...] but the postprocessing (Invertd ->
        # Spacingd.inverse -> spatial_resample) is channel-first [C, ...]:
        # keeping the batch dim makes MONAI read batch as the channel axis and
        # the channel as a spatial axis, which inflates the inverse grid. Drop
        # the batch dim so "pred" is [C, D, H, W] like "image".
        data["pred"] = data["pred"].squeeze(0)

        # SaveImaged (the writer at the tail) is skipped: the daemon wants the
        # mask in memory. Activationsd(softmax) -> Invertd -> AsDiscreted
        # (argmax) run as the bundle defines them.
        for transform in self._iter_transforms(self._postprocessing):
            if type(transform).__name__ in _SKIP_POSTPROCESSING:
                continue
            data = transform(data)

        pred = data["pred"]
        # The bundle may still be on the GPU; the daemon writes bytes, so the
        # tensor is detached and brought to the CPU before numpy sees it.
        if hasattr(pred, "detach"):
            pred = pred.detach().cpu()
        # AsDiscreted(argmax=True) returns a class index per voxel; the cast
        # to uint8 is the seam `reject_mask` accepts (one unpacked byte per
        # pixel, 0 or 1).
        mask = numpy.asarray(pred, dtype=numpy.uint8)
        # AsDiscreted collapses the channel axis to one class index, but may
        # leave a leading singleton (batch) axis; the daemon's `reject_mask`
        # expects exactly (z, rows, columns), so drop leading size-1 axes.
        while mask.ndim > 3 and mask.shape[0] == 1:
            mask = mask[0]
        return mask
