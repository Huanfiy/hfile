use gtk4::{gdk, glib, prelude::*, ApplicationWindow};
use x11::{xinput2 as xi, xlib};

pub fn connect(window: &ApplicationWindow, navigate: impl Fn(u32) + Clone + 'static) {
    let display = WidgetExt::display(window);
    // GTK 4.14 only clears implicit grabs for buttons 1–5. With 8/9 the old
    // cell stays grabbed, even after release, until a tab or directory change.
    if gtk4::minor_version() == 14 && display.type_().name() == "GdkX11Display" {
        connect_x11(window, &display, navigate);
        return;
    }
    for button in [8, 9] {
        let click = gtk4::GestureClick::new();
        click.set_button(button);
        click.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let navigate = navigate.clone();
        click.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk4::EventSequenceState::Claimed);
            navigate(button);
        });
        window.add_controller(click);
    }
}

extern "C" {
    fn gdk_x11_display_get_xdisplay(display: *mut gdk::ffi::GdkDisplay) -> *mut xlib::Display;
    fn gdk_x11_surface_get_xid(surface: *mut gdk::ffi::GdkSurface) -> xlib::Window;
}

fn connect_x11(
    window: &ApplicationWindow,
    display: &gdk::Display,
    navigate: impl Fn(u32) + 'static,
) {
    let (mut opcode, mut event, mut error) = (0, 0, 0);
    // SAFETY: the caller checked the GDK backend. Query the server's actual
    // XInput opcode so another extension's cookie is never read as a button.
    unsafe {
        let xdisplay = gdk_x11_display_get_xdisplay(display.as_ptr());
        xlib::XQueryExtension(
            xdisplay,
            c"XInputExtension".as_ptr(),
            &mut opcode,
            &mut event,
            &mut error,
        );
    }
    let weak = window.downgrade();
    display.connect_local("xevent", false, move |args| {
        let ptr = args[1].get::<glib::types::Pointer>().unwrap();
        // SAFETY: GDK owns this XEvent and its cookie data for this signal only.
        let event = unsafe { &*ptr.cast::<xlib::XEvent>() };
        let handled = history_button(event, opcode).is_some_and(|(target, button, pressed)| {
            let Some(surface) = weak.upgrade().and_then(|w| w.surface()) else {
                return false;
            };
            // Only consume events targeting this window, not dialogs or popovers.
            if unsafe { gdk_x11_surface_get_xid(surface.as_ptr()) } != target {
                return false;
            }
            if pressed {
                navigate(button);
            }
            true
        });
        Some(handled.to_value())
    });
}

fn history_button(event: &xlib::XEvent, opcode: i32) -> Option<(xlib::Window, u32, bool)> {
    // SAFETY: each union member is selected by its X event tag. Generic events
    // require both an XInput extension match and the XI button event subtype.
    let (target, button, pressed) = unsafe {
        match event.get_type() {
            xlib::ButtonPress | xlib::ButtonRelease => (
                event.button.window,
                event.button.button,
                event.get_type() == xlib::ButtonPress,
            ),
            xlib::GenericEvent => {
                let cookie = &event.generic_event_cookie;
                if cookie.extension != opcode
                    || !matches!(cookie.evtype, xi::XI_ButtonPress | xi::XI_ButtonRelease)
                {
                    return None;
                }
                let ev = cookie.data.cast::<xi::XIDeviceEvent>().as_ref()?;
                (
                    ev.event,
                    ev.detail as u32,
                    cookie.evtype == xi::XI_ButtonPress,
                )
            }
            _ => return None,
        }
    };
    matches!(button, 8 | 9).then_some((target, button, pressed))
}
