-- Wallflux palette for Hyprland's Lua config — {{ mode }}.
-- Source: {{ image }}
-- Write it to e.g. ~/.config/hypr/generated/color.lua and `require` it from
-- hyprland.lua. Reload with `hyprctl reload` (see the post_hook example).
local colors = {
	primary = "{{ colors.primary.hex }}",
	secondary = "{{ colors.secondary.hex }}",
	tertiary = "{{ colors.tertiary.hex }}",
	surface = "{{ colors.surface.hex }}",
	text = "{{ colors.on_background.hex }}",

	source_color = "{{ source.hex }}",
	background = "{{ colors.background.hex }}",
	on_background = "{{ colors.on_background.hex }}",

	on_primary = "{{ colors.on_primary.hex }}",
	primary_container = "{{ colors.primary_container.hex }}",
	on_primary_container = "{{ colors.on_primary_container.hex }}",
	inverse_primary = "{{ colors.inverse_primary.hex }}",

	on_secondary = "{{ colors.on_secondary.hex }}",
	secondary_container = "{{ colors.secondary_container.hex }}",
	on_secondary_container = "{{ colors.on_secondary_container.hex }}",

	error = "{{ colors.error.hex }}",
	surface_dim = "{{ colors.surface_dim.hex }}",
	surface_bright = "{{ colors.surface_bright.hex }}",

	surface_container_lowest = "{{ colors.surface_container_lowest.hex }}",
	surface_container_low = "{{ colors.surface_container_low.hex }}",
	surface_container = "{{ colors.surface_container.hex }}",
	surface_container_high = "{{ colors.surface_container_high.hex }}",
	surface_container_highest = "{{ colors.surface_container_highest.hex }}",

	outline = "{{ colors.outline.hex }}",
	outline_variant = "{{ colors.outline_variant.hex }}",
}

return colors
