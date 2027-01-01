gpui: Hidden and scrollable overflow now clips children and pointer hits to
the inner rounded border, including through nested and cached views.
Construct rectangular masks with `ContentMask::new(bounds)` and clone them
when reusing them. For scene primitives, including `PaintedPath::new`, use
`GpuContentMask::new(scaled_bounds)` or `scene.scale_content_mask(&mask, scale)`
to store rounded clips in the destination scene.
