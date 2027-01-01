gpui: `multi_stop_linear_gradient` and `multi_stop_radial_gradient` create
gradient backgrounds with two or more color stops, the linear one with an angle
and a box for its line given as fractions of the box it fills. Use one with
`bg` or `Window::paint_multi_stop_gradient`. `Fill` has a new
`MultiStopGradient` variant, so exhaustive matches on `Fill` need an arm for it.
