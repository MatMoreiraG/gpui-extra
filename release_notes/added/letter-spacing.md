gpui: Space out or tighten text with `Styled::letter_spacing`, like CSS
`letter-spacing`. Shaping, wrapping, truncation, hit testing and selection
follow the spacing. Custom `LineWrapper` users can set it with
`LineWrapper::set_letter_spacing`.
