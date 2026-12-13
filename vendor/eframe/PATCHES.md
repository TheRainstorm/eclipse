# Local changes

Based on eframe 0.29.1 from crates.io, under its original MIT OR Apache-2.0 license.

`request_vsync` / `vsync_result` allow changing the swap interval of the current
native Glow viewport. Requests are applied through glutin with the owning surface
current, before the next swap, for both deferred and immediate viewports.
Failures are returned to the application. Surface recreation reapplies the last
request. The default NativeOptions setting is otherwise unchanged.

Native video presentation can retain an unchanged egui UI layer while running
video callbacks every frame. Both viewport paint paths ask the Glow painter
whether a pending texture delta actually changes content: a repeated, identical
full font atlas at the requested DPI does not invalidate that layer. Other
texture updates and frees still force painting. This query is lazy and runs only
for active presenters that opt into UI caching.

During that same pass, the painter reports conservative mesh bounds following
a single callback, padded in physical pixels for rounding and filtering.
The Windows compositor can skip transparent UI samples when video clears
the entire layer. Ambiguous geometry or multiple callbacks require the full
layer, and presenters that ignore the bounds keep their previous behavior.
