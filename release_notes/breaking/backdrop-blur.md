gpui: Apply a live Gaussian blur behind an element with
`Styled::backdrop_blur(px(12.))` or `Window::paint_backdrop_blur`.
Add `backdrop_blur: px(0.)` to complete `Style` literals and
`backdrop_blur: None` to complete `StyleRefinement` literals.
Handle `RenderPassBoundary::BackdropBlur` in custom renderers.
