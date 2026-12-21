use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

use indexmap::IndexSet;

use crate::utils::alive_tracker::{AliveTracker, IsAlive};
use crate::wayland::shell::xdg::{XdgPopupSurfaceData, XdgToplevelSurfaceData};
use crate::{
    utils::{Rectangle, Serial},
    wayland::{
        compositor,
        shell::xdg::{PopupState, XdgShellState, MAX_POPUP_DEPTH, XDG_POPUP_ROLE, XDG_TOPLEVEL_ROLE},
    },
};

use wayland_protocols::{
    xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1,
    xdg::dialog::v1::server::xdg_dialog_v1,
    xdg::shell::server::{
        xdg_popup::XdgPopup, xdg_surface, xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base,
    },
};

use wayland_server::{protocol::wl_surface, DataInit, Dispatch, DisplayHandle, Resource, Weak};

use super::{
    PopupConfigure, SurfaceCachedState, ToplevelConfigure, XdgPopupSurfaceRoleAttributes,
    XdgPositionerUserData, XdgShellHandler, XdgToplevelSurfaceRoleAttributes,
};

mod toplevel;
use toplevel::make_toplevel_handle;
pub use toplevel::{get_parent, send_toplevel_configure};

mod popup;
pub use popup::{make_popup_handle, send_popup_configure};

/// User data of XdgSurface
#[derive(Debug)]
pub struct XdgSurfaceUserData {
    pub(crate) known_surfaces: Arc<Mutex<IndexSet<Weak<xdg_surface::XdgSurface>>>>,
    pub(crate) wl_surface: wl_surface::WlSurface,
    pub(crate) wm_base: xdg_wm_base::XdgWmBase,
    pub(crate) has_active_role: AtomicBool,
}

impl<D> Dispatch<XdgSurface, XdgSurfaceUserData, D> for XdgShellState
where
    D: Dispatch<XdgSurface, XdgSurfaceUserData>,
    D: Dispatch<XdgToplevel, XdgShellSurfaceUserData>,
    D: Dispatch<XdgPopup, XdgShellSurfaceUserData>,
    D: XdgShellHandler,
    D: 'static,
{
    fn request(
        state: &mut D,
        _client: &wayland_server::Client,
        xdg_surface: &XdgSurface,
        request: xdg_surface::Request,
        data: &XdgSurfaceUserData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            xdg_surface::Request::Destroy => {
                data.known_surfaces
                    .lock()
                    .unwrap()
                    .swap_remove(&xdg_surface.downgrade());

                if !data.wl_surface.alive() {
                    // the wl_surface is destroyed, this means the client is not
                    // trying to change the role but it's a cleanup (possibly a
                    // disconnecting client), ignore the protocol check.
                    return;
                }

                if compositor::get_role(&data.wl_surface).is_none() {
                    // No role assigned to the surface, we can exit early.
                    return;
                }

                if data.has_active_role.load(Ordering::Acquire) {
                    data.wm_base.post_error(
                        xdg_wm_base::Error::Role,
                        "xdg_surface was destroyed before its role object",
                    );
                }
            }
            xdg_surface::Request::GetToplevel { id } => {
                // An xdg_surface has at most one role object at a time.
                if data.has_active_role.load(Ordering::Acquire) {
                    xdg_surface.post_error(
                        xdg_surface::Error::AlreadyConstructed,
                        "the xdg_surface already has a role object",
                    );
                    return;
                }

                // We now can assign a role to the surface
                let surface = &data.wl_surface;
                let shell = &data.wm_base;

                if compositor::give_role(surface, XDG_TOPLEVEL_ROLE).is_err() {
                    shell.post_error(xdg_wm_base::Error::Role, "Surface already has a role.");
                    return;
                }

                data.has_active_role.store(true, Ordering::Release);

                let initial = compositor::with_states(surface, |states| {
                    let initial = states.data_map.insert_if_missing_threadsafe(|| {
                        Mutex::new(XdgToplevelSurfaceRoleAttributes::default())
                    });

                    // Initialize the toplevel capabilities from the default capabilities
                    let default_capabilities = &state.xdg_shell_state().default_capabilities;
                    let current_capabilties = &mut states
                        .data_map
                        .get::<Mutex<XdgToplevelSurfaceRoleAttributes>>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .current
                        .capabilities;
                    current_capabilties.replace(default_capabilities.capabilities.iter().copied());

                    initial
                });

                if initial {
                    compositor::add_post_commit_hook::<D, _>(
                        surface,
                        super::super::ToplevelSurface::commit_hook,
                    );
                }

                let toplevel = data_init.init(
                    id,
                    XdgShellSurfaceUserData {
                        wl_surface: data.wl_surface.clone(),
                        xdg_surface: xdg_surface.clone(),
                        wm_base: data.wm_base.clone(),
                        decoration: Default::default(),
                        dialog: Default::default(),
                        alive_tracker: Default::default(),
                    },
                );

                state
                    .xdg_shell_state()
                    .known_toplevels
                    .push(make_toplevel_handle(&toplevel));

                let handle = make_toplevel_handle(&toplevel);

                XdgShellHandler::new_toplevel(state, handle);
            }
            xdg_surface::Request::GetPopup {
                id,
                parent,
                positioner,
            } => {
                let positioner_data = *positioner
                    .data::<XdgPositionerUserData>()
                    .unwrap()
                    .inner
                    .lock()
                    .unwrap();

                // An xdg_surface has at most one role object at a time. A second get_popup would
                // also move the popup (and the popups above it) under another parent.
                if data.has_active_role.load(Ordering::Acquire) {
                    xdg_surface.post_error(
                        xdg_surface::Error::AlreadyConstructed,
                        "the xdg_surface already has a role object",
                    );
                    return;
                }

                let mut parent_surface = parent.as_ref().map(|parent| {
                    let parent_data = parent.data::<XdgSurfaceUserData>().unwrap();
                    parent_data.wl_surface.clone()
                });

                // We now can assign a role to the surface
                let surface = &data.wl_surface;
                let shell = &data.wm_base;

                let mut refused = false;
                if let (Some(parent), Some(parent_surface_ref)) = (parent.as_ref(), parent_surface.as_ref()) {
                    match check_popup_parent(surface, parent, parent_surface_ref) {
                        PopupParent::Valid => {}
                        // A popup that is its own parent, or the parent of one of its ancestors,
                        // would make the parent chain a cycle, and walking it
                        // (find_popup_root_surface and the like) would never end.
                        PopupParent::Cycle => {
                            shell.post_error(
                                xdg_wm_base::Error::InvalidPopupParent,
                                "the parent of a popup must not be the popup itself or one of its children",
                            );
                            return;
                        }
                        // A parent without a role could get one later, deep in another popup
                        // tree, and take this popup (and the popups above it) along.
                        PopupParent::NoRole => {
                            shell.post_error(
                                xdg_wm_base::Error::InvalidPopupParent,
                                "the parent of a popup must have a role",
                            );
                            return;
                        }
                        // Not an error: the popup is created without a parent, marked as refused,
                        // and the compositor sends it popup_done.
                        PopupParent::Refused => {
                            parent_surface = None;
                            refused = true;
                        }
                    }
                }

                let attributes = XdgPopupSurfaceRoleAttributes {
                    parent: parent_surface,
                    refused,
                    server_pending: Some(PopupState {
                        // Set the positioner data as the popup geometry
                        geometry: positioner_data.get_geometry(),
                        positioner: positioner_data,
                    }),
                    ..Default::default()
                };
                if compositor::give_role(surface, XDG_POPUP_ROLE).is_err() {
                    shell.post_error(xdg_wm_base::Error::Role, "Surface already has a role.");
                    return;
                }

                data.has_active_role.store(true, Ordering::Release);

                let initial = compositor::with_states(surface, |states| {
                    let inserted = states.data_map.insert_if_missing_threadsafe(|| {
                        Mutex::new(XdgPopupSurfaceRoleAttributes::default())
                    });
                    *states
                        .data_map
                        .get::<XdgPopupSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap() = attributes;
                    inserted
                });

                if initial {
                    compositor::add_pre_commit_hook::<D, _>(
                        surface,
                        super::super::PopupSurface::pre_commit_hook,
                    );
                    compositor::add_post_commit_hook::<D, _>(
                        surface,
                        super::super::PopupSurface::post_commit_hook,
                    );
                }

                let popup = data_init.init(
                    id,
                    XdgShellSurfaceUserData {
                        wl_surface: data.wl_surface.clone(),
                        xdg_surface: xdg_surface.clone(),
                        wm_base: data.wm_base.clone(),
                        decoration: Default::default(),
                        dialog: Default::default(),
                        alive_tracker: Default::default(),
                    },
                );

                state
                    .xdg_shell_state()
                    .known_popups
                    .push(make_popup_handle(&popup));

                let handle = make_popup_handle(&popup);

                XdgShellHandler::new_popup(state, handle, positioner_data);
            }
            xdg_surface::Request::SetWindowGeometry { x, y, width, height } => {
                // Check the role of the surface, this can be either xdg_toplevel
                // or xdg_popup. If none of the role matches the xdg_surface has no role set
                // which is a protocol error.
                let surface = &data.wl_surface;

                let role = compositor::get_role(surface);

                if role.is_none() {
                    xdg_surface.post_error(
                        xdg_surface::Error::NotConstructed,
                        "xdg_surface must have a role.",
                    );
                    return;
                }

                if role != Some(XDG_TOPLEVEL_ROLE) && role != Some(XDG_POPUP_ROLE) {
                    data.wm_base.post_error(
                        xdg_wm_base::Error::Role,
                        "xdg_surface must have a role of xdg_toplevel or xdg_popup.",
                    );
                }

                if width <= 0 || height <= 0 {
                    xdg_surface.post_error(
                        xdg_surface::Error::InvalidSize,
                        "width and height of the window geometry must be greater than zero.",
                    );
                    return;
                }

                compositor::with_states(surface, |states| {
                    states.cached_state.get::<SurfaceCachedState>().pending().geometry =
                        Some(Rectangle::new((x, y).into(), (width, height).into()));
                });
            }
            xdg_surface::Request::AckConfigure { serial } => {
                let serial = Serial::from(serial);
                let surface = &data.wl_surface;

                // Check the role of the surface, this can be either xdg_toplevel
                // or xdg_popup. If none of the role matches the xdg_surface has no role set
                // which is a protocol error.
                if compositor::get_role(surface).is_none() {
                    xdg_surface.post_error(
                        xdg_surface::Error::NotConstructed,
                        "xdg_surface must have a role.",
                    );
                    return;
                }

                // Find the correct configure state for the provided serial
                // discard all configure states that are older than the provided
                // serial.
                // If no matching serial can be found raise a protocol error
                //
                // Invoke the user impl with the found configuration
                // This has to include the serial and the role specific data.
                // - For xdg_popup there is no data.
                // - For xdg_toplevel send the state data including
                //   width, height, min/max size, maximized, fullscreen, resizing, activated
                //
                // This can be used to integrate custom protocol extensions
                let found_configure = compositor::with_states(surface, |states| {
                    if states.role == Some(XDG_TOPLEVEL_ROLE) {
                        Ok(states
                            .data_map
                            .get::<XdgToplevelSurfaceData>()
                            .unwrap()
                            .lock()
                            .unwrap()
                            .ack_configure(serial))
                    } else if states.role == Some(XDG_POPUP_ROLE) {
                        Ok(states
                            .data_map
                            .get::<XdgPopupSurfaceData>()
                            .unwrap()
                            .lock()
                            .unwrap()
                            .ack_configure(serial))
                    } else {
                        Err(())
                    }
                });

                let configure = match found_configure {
                    Ok(Some(configure)) => configure,
                    Ok(None) => {
                        data.wm_base.post_error(
                            xdg_wm_base::Error::InvalidSurfaceState,
                            format!("wrong configure serial: {}", <u32>::from(serial)),
                        );
                        return;
                    }
                    Err(()) => {
                        data.wm_base.post_error(
                            xdg_wm_base::Error::Role as u32,
                            "xdg_surface must have a role of xdg_toplevel or xdg_popup.",
                        );
                        return;
                    }
                };

                XdgShellHandler::ack_configure(state, surface.clone(), configure);
            }
            _ => unreachable!(),
        }
    }
}

/// What a requested popup parent would make of the popup tree.
enum PopupParent {
    /// The popup can be added under the parent.
    Valid,
    /// The parent is the popup itself or one of its children.
    Cycle,
    /// The parent has no role.
    NoRole,
    /// The popup would be deeper than [`MAX_POPUP_DEPTH`], or the parent is a popup that was
    /// refused or whose xdg_popup is gone.
    Refused,
}

/// Checks the parent `parent` (with the wl_surface `parent_surface`) of the new popup `surface`.
///
/// Walks up the parent chain at most [`MAX_POPUP_DEPTH`] steps. When the walk stops at the limit,
/// the result is [`PopupParent::Refused`], never [`PopupParent::Valid`]: a cycle further up has not
/// been ruled out. The parent chains that exist are never deeper than the limit (this check, the
/// already_constructed check of get_popup, and the not_the_topmost_popup check of
/// xdg_popup.destroy keep it so), so a cycle is always found within the limit.
fn check_popup_parent(
    surface: &wl_surface::WlSurface,
    parent: &xdg_surface::XdgSurface,
    parent_surface: &wl_surface::WlSurface,
) -> PopupParent {
    if parent_surface == surface {
        return PopupParent::Cycle;
    }
    match compositor::get_role(parent_surface) {
        None => return PopupParent::NoRole,
        Some(XDG_POPUP_ROLE) => {
            let alive = parent
                .data::<XdgSurfaceUserData>()
                .is_some_and(|data| data.has_active_role.load(Ordering::Acquire));
            if !alive {
                return PopupParent::Refused;
            }
        }
        Some(_) => return PopupParent::Valid,
    }
    let mut current = parent_surface.clone();
    let mut depth = 0;
    loop {
        if current == *surface {
            return PopupParent::Cycle;
        }
        if compositor::get_role(&current) != Some(XDG_POPUP_ROLE) {
            return PopupParent::Valid;
        }
        let (refused, next) = compositor::with_states(&current, |states| {
            states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .map(|data| {
                    let data = data.lock().unwrap();
                    (data.refused, data.parent.clone())
                })
                .unwrap_or((false, None))
        });
        if refused {
            return PopupParent::Refused;
        }
        depth += 1;
        if depth >= MAX_POPUP_DEPTH {
            return PopupParent::Refused;
        }
        match next {
            Some(next) => current = next,
            None => return PopupParent::Valid,
        }
    }
}

/// User data of xdg toplevel surface
#[derive(Debug)]
pub struct XdgShellSurfaceUserData {
    pub(crate) wl_surface: wl_surface::WlSurface,
    pub(crate) wm_base: xdg_wm_base::XdgWmBase,
    pub(crate) xdg_surface: xdg_surface::XdgSurface,
    pub(crate) decoration: Mutex<Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>>,
    pub(crate) dialog: Mutex<Option<xdg_dialog_v1::XdgDialogV1>>,

    pub(crate) alive_tracker: AliveTracker,
}

impl IsAlive for XdgToplevel {
    #[inline]
    fn alive(&self) -> bool {
        let data: &XdgShellSurfaceUserData = self.data().unwrap();
        data.alive_tracker.alive()
    }
}

impl IsAlive for XdgPopup {
    #[inline]
    fn alive(&self) -> bool {
        let data: &XdgShellSurfaceUserData = self.data().unwrap();
        data.alive_tracker.alive()
    }
}

#[cfg(test)]
mod tests {
    //! These tests talk to the compositor side over a socket pair with hand-written wire messages,
    //! so that they need no Wayland client library.

    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::Arc,
    };

    use wayland_server::{
        backend::{ClientData, ClientId, DisconnectReason},
        protocol::wl_seat,
        Client, Display,
    };

    use super::*;
    use crate::{
        input::{SeatHandler, SeatState},
        wayland::{
            compositor::{CompositorClientState, CompositorHandler, CompositorState},
            shell::xdg::{PopupSurface, PositionerState, ToplevelSurface},
        },
    };

    struct State {
        compositor_state: CompositorState,
        xdg_shell_state: XdgShellState,
        seat_state: SeatState<Self>,
    }

    impl SeatHandler for State {
        type KeyboardFocus = wl_surface::WlSurface;
        type PointerFocus = wl_surface::WlSurface;
        type TouchFocus = wl_surface::WlSurface;
        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat_state
        }
    }

    impl CompositorHandler for State {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor_state
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<TestClientData>().unwrap().compositor_state
        }
        fn commit(&mut self, _: &wl_surface::WlSurface) {}
    }

    impl XdgShellHandler for State {
        fn xdg_shell_state(&mut self) -> &mut XdgShellState {
            &mut self.xdg_shell_state
        }
        fn new_toplevel(&mut self, _: ToplevelSurface) {}
        fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}
        fn grab(&mut self, _: PopupSurface, _: wl_seat::WlSeat, _: Serial) {}
        fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
    }

    crate::delegate_compositor!(State);
    crate::delegate_seat!(State);
    crate::delegate_xdg_shell!(State);

    #[derive(Default)]
    struct TestClientData {
        compositor_state: CompositorClientState,
    }
    impl ClientData for TestClientData {
        fn initialized(&self, _: ClientId) {}
        fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
    }

    /// The compositor side: a display with the compositor and xdg-shell globals.
    struct Server {
        display: Display<State>,
        state: State,
    }

    impl Server {
        fn new() -> Self {
            let display = Display::<State>::new().unwrap();
            let dh = display.handle();
            let state = State {
                compositor_state: CompositorState::new::<State>(&dh),
                xdg_shell_state: XdgShellState::new::<State>(&dh),
                seat_state: SeatState::new(),
            };
            Server { display, state }
        }

        fn connect(&mut self) -> RawClient {
            let (server, client) = UnixStream::pair().unwrap();
            self.display
                .handle()
                .insert_client(server, Arc::new(TestClientData::default()))
                .unwrap();
            client.set_nonblocking(true).unwrap();
            let mut client = RawClient {
                stream: client,
                next_id: 2,
                globals: Vec::new(),
            };
            // wl_display.get_registry
            let registry = client.next_new_id();
            client.send(1, 1, &[registry]);
            self.roundtrip();
            for (object, opcode, body) in client.events() {
                if (object, opcode) == (2, 0) {
                    let name = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    let len = u32::from_ne_bytes(body[4..8].try_into().unwrap()) as usize;
                    let interface = String::from_utf8(body[8..8 + len - 1].to_vec()).unwrap();
                    client.globals.push((name, interface));
                }
            }
            client
        }

        fn roundtrip(&mut self) {
            self.display.dispatch_clients(&mut self.state).unwrap();
            self.display.flush_clients().unwrap();
        }
    }

    /// A client that writes raw wire messages.
    struct RawClient {
        stream: UnixStream,
        next_id: u32,
        globals: Vec<(u32, String)>,
    }

    impl RawClient {
        fn next_new_id(&mut self) -> u32 {
            let id = self.next_id;
            self.next_id += 1;
            id
        }

        fn send(&mut self, object: u32, opcode: u16, args: &[u32]) {
            let args: Vec<u8> = args.iter().flat_map(|arg| arg.to_ne_bytes()).collect();
            let size = (8 + args.len()) as u32;
            let mut message = Vec::new();
            message.extend_from_slice(&object.to_ne_bytes());
            message.extend_from_slice(&((size << 16) | opcode as u32).to_ne_bytes());
            message.extend_from_slice(&args);
            self.stream.write_all(&message).unwrap();
        }

        /// wl_registry.bind of the global named `interface`. Returns the new object id.
        fn bind(&mut self, interface: &str, version: u32) -> u32 {
            let name = self.globals.iter().find(|(_, i)| i == interface).unwrap().0;
            let id = self.next_new_id();
            let mut string = interface.as_bytes().to_vec();
            string.push(0);
            let len = string.len() as u32;
            while !string.len().is_multiple_of(4) {
                string.push(0);
            }
            let mut args = vec![name, len];
            args.extend(
                string
                    .chunks(4)
                    .map(|word| u32::from_ne_bytes(word.try_into().unwrap())),
            );
            args.extend([version, id]);
            self.send(2, 0, &args);
            id
        }

        /// The events received so far, as (object, opcode, body).
        fn events(&mut self) -> Vec<(u32, u16, Vec<u8>)> {
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match self.stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("{e}"),
                }
            }
            let mut events = Vec::new();
            let mut at = 0;
            while at + 8 <= data.len() {
                let object = u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
                let word = u32::from_ne_bytes(data[at + 4..at + 8].try_into().unwrap());
                let (size, opcode) = ((word >> 16) as usize, (word & 0xffff) as u16);
                events.push((object, opcode, data[at + 8..at + size].to_vec()));
                at += size;
            }
            events
        }

        /// The protocol error received so far (wl_display.error), as (object, code).
        fn protocol_error(&mut self) -> Option<(u32, u32)> {
            self.events()
                .into_iter()
                .find(|(object, opcode, _)| (*object, *opcode) == (1, 0))
                .map(|(_, _, body)| {
                    (
                        u32::from_ne_bytes(body[0..4].try_into().unwrap()),
                        u32::from_ne_bytes(body[4..8].try_into().unwrap()),
                    )
                })
        }
    }

    /// wl_compositor.create_surface
    const CREATE_SURFACE: u16 = 0;
    /// xdg_wm_base.create_positioner
    const CREATE_POSITIONER: u16 = 1;
    /// xdg_wm_base.get_xdg_surface
    const GET_XDG_SURFACE: u16 = 2;
    /// xdg_positioner.set_size
    const SET_SIZE: u16 = 1;
    /// xdg_positioner.set_anchor_rect
    const SET_ANCHOR_RECT: u16 = 2;
    /// xdg_surface.get_toplevel
    const GET_TOPLEVEL: u16 = 1;
    /// xdg_surface.get_popup
    const GET_POPUP: u16 = 2;
    /// xdg_surface.set_window_geometry
    const SET_WINDOW_GEOMETRY: u16 = 3;
    /// xdg_wm_base.error.invalid_popup_parent
    const INVALID_POPUP_PARENT: u32 = 3;
    /// xdg_surface.error.invalid_size
    const INVALID_SIZE: u32 = 5;

    /// The globals a shell client binds, and a positioner for popups.
    struct Shell {
        compositor: u32,
        wm_base: u32,
        positioner: u32,
    }

    impl Shell {
        fn new(server: &mut Server, client: &mut RawClient) -> Self {
            let compositor = client.bind("wl_compositor", 1);
            let wm_base = client.bind("xdg_wm_base", 1);
            let positioner = client.next_new_id();
            client.send(wm_base, CREATE_POSITIONER, &[positioner]);
            client.send(positioner, SET_SIZE, &[10, 10]);
            client.send(positioner, SET_ANCHOR_RECT, &[0, 0, 1, 1]);
            server.roundtrip();
            Shell {
                compositor,
                wm_base,
                positioner,
            }
        }

        /// A new wl_surface and its xdg_surface (without a role yet). Returns the xdg_surface id.
        fn xdg_surface(&self, server: &mut Server, client: &mut RawClient) -> u32 {
            self.surface_and_xdg_surface(server, client).1
        }

        /// A new wl_surface and its xdg_surface (without a role yet). Returns (wl_surface id,
        /// xdg_surface id).
        fn surface_and_xdg_surface(&self, server: &mut Server, client: &mut RawClient) -> (u32, u32) {
            let surface = client.next_new_id();
            client.send(self.compositor, CREATE_SURFACE, &[surface]);
            let xdg_surface = self.get_xdg_surface(server, client, self.wm_base, surface);
            (surface, xdg_surface)
        }

        /// xdg_wm_base.get_xdg_surface for `surface` on `wm_base`. Returns the xdg_surface id.
        fn get_xdg_surface(
            &self,
            server: &mut Server,
            client: &mut RawClient,
            wm_base: u32,
            surface: u32,
        ) -> u32 {
            let xdg_surface = client.next_new_id();
            client.send(wm_base, GET_XDG_SURFACE, &[xdg_surface, surface]);
            server.roundtrip();
            xdg_surface
        }

        /// xdg_surface.get_popup with the parent `parent` (an xdg_surface id). Returns the
        /// xdg_popup id.
        fn get_popup(
            &self,
            server: &mut Server,
            client: &mut RawClient,
            xdg_surface: u32,
            parent: u32,
        ) -> u32 {
            let popup = client.next_new_id();
            client.send(xdg_surface, GET_POPUP, &[popup, parent, self.positioner]);
            server.roundtrip();
            popup
        }

        /// A toplevel window. Returns its xdg_surface id.
        fn window(&self, server: &mut Server, client: &mut RawClient) -> u32 {
            let window = self.xdg_surface(server, client);
            let toplevel = client.next_new_id();
            client.send(window, GET_TOPLEVEL, &[toplevel]);
            server.roundtrip();
            window
        }

        /// A new popup (and its xdg_surface) under `parent`. Returns (xdg_surface id, xdg_popup id).
        fn popup(&self, server: &mut Server, client: &mut RawClient, parent: u32) -> (u32, u32) {
            let xdg_surface = self.xdg_surface(server, client);
            let popup = self.get_popup(server, client, xdg_surface, parent);
            (xdg_surface, popup)
        }

        /// A chain of `n` popups, the first under `parent`. Returns their (xdg_surface id,
        /// xdg_popup id), from the bottom.
        fn chain(
            &self,
            server: &mut Server,
            client: &mut RawClient,
            parent: u32,
            n: usize,
        ) -> Vec<(u32, u32)> {
            let mut popups: Vec<(u32, u32)> = Vec::new();
            for _ in 0..n {
                let parent = popups.last().map_or(parent, |&(xdg_surface, _)| xdg_surface);
                popups.push(self.popup(server, client, parent));
            }
            popups
        }
    }

    /// The server side of the client's xdg_popup `popup`: whether it was refused, and whether it
    /// has a parent.
    fn refused_and_parent(server: &Server, popup: u32) -> (bool, bool) {
        let surface = server
            .state
            .xdg_shell_state
            .popup_surfaces()
            .iter()
            .find(|surface| surface.xdg_popup().id().protocol_id() == popup)
            .expect("the popup on the server side")
            .clone();
        (surface.is_refused(), surface.get_parent_surface().is_some())
    }

    /// xdg_popup.destroy
    const POPUP_DESTROY: u16 = 0;
    /// xdg_surface.error.already_constructed
    const ALREADY_CONSTRUCTED: u32 = 2;
    /// xdg_wm_base.error.not_the_topmost_popup
    const NOT_THE_TOPMOST_POPUP: u32 = 2;

    #[test]
    fn a_popup_that_is_its_own_parent_is_refused() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let popup = shell.xdg_surface(&mut server, &mut client);
        shell.get_popup(&mut server, &mut client, popup, popup);
        assert_eq!(
            client.protocol_error(),
            Some((shell.wm_base, INVALID_POPUP_PARENT))
        );
    }

    #[test]
    fn a_popup_parent_without_a_role_is_refused() {
        // This also refuses popups that would be parents of each other: the first step of making
        // two of them (a popup under an xdg_surface without a role) is refused already.
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let first = shell.xdg_surface(&mut server, &mut client);
        let second = shell.xdg_surface(&mut server, &mut client);
        shell.get_popup(&mut server, &mut client, first, second);
        assert_eq!(
            client.protocol_error(),
            Some((shell.wm_base, INVALID_POPUP_PARENT))
        );
    }

    #[test]
    fn popups_up_to_the_depth_limit_are_added_and_deeper_ones_are_refused() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        // Depth 1 to MAX_POPUP_DEPTH + 2: the last two are refused, without a protocol error.
        let popups = shell.chain(&mut server, &mut client, window, MAX_POPUP_DEPTH + 2);
        assert_eq!(client.protocol_error(), None);
        for (depth, &(_, popup)) in (1..).zip(&popups) {
            let expected = if depth <= MAX_POPUP_DEPTH {
                (false, true)
            } else {
                (true, false)
            };
            assert_eq!(refused_and_parent(&server, popup), expected, "depth {depth}");
        }
    }

    #[test]
    fn a_second_role_object_on_an_xdg_surface_is_refused() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        let (xdg_surface, _) = shell.popup(&mut server, &mut client, window);
        shell.get_popup(&mut server, &mut client, xdg_surface, window);
        assert_eq!(client.protocol_error(), Some((xdg_surface, ALREADY_CONSTRUCTED)));

        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        let toplevel = client.next_new_id();
        client.send(window, GET_TOPLEVEL, &[toplevel]);
        server.roundtrip();
        assert_eq!(client.protocol_error(), Some((window, ALREADY_CONSTRUCTED)));
    }

    #[test]
    fn a_popup_with_a_child_popup_cannot_be_destroyed() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        let popups = shell.chain(&mut server, &mut client, window, 2);
        client.send(popups[0].1, POPUP_DESTROY, &[]);
        server.roundtrip();
        assert_eq!(
            client.protocol_error(),
            Some((shell.wm_base, NOT_THE_TOPMOST_POPUP))
        );

        // From the top down is fine, and the xdg_surface can then get a popup again.
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        let popups = shell.chain(&mut server, &mut client, window, 2);
        client.send(popups[1].1, POPUP_DESTROY, &[]);
        client.send(popups[0].1, POPUP_DESTROY, &[]);
        server.roundtrip();
        let again = shell.get_popup(&mut server, &mut client, popups[0].0, window);
        assert_eq!(client.protocol_error(), None);
        assert_eq!(refused_and_parent(&server, again), (false, true));
    }

    #[test]
    fn popups_under_a_refused_popup_or_a_destroyed_one_are_refused() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        let popups = shell.chain(&mut server, &mut client, window, MAX_POPUP_DEPTH + 1);
        // Under the refused popup at the top.
        let (_, child) = shell.popup(&mut server, &mut client, popups[MAX_POPUP_DEPTH].0);
        assert_eq!(refused_and_parent(&server, child), (true, false));
        // Under a popup whose xdg_popup was destroyed (its xdg_surface is still there).
        let (gone, gone_popup) = shell.popup(&mut server, &mut client, window);
        client.send(gone_popup, POPUP_DESTROY, &[]);
        server.roundtrip();
        let (_, child) = shell.popup(&mut server, &mut client, gone);
        assert_eq!(refused_and_parent(&server, child), (true, false));
        assert_eq!(client.protocol_error(), None);
    }

    #[test]
    fn a_popup_of_a_popup_of_a_toplevel_is_accepted() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.xdg_surface(&mut server, &mut client);
        let toplevel = client.next_new_id();
        client.send(window, GET_TOPLEVEL, &[toplevel]);
        let first = shell.xdg_surface(&mut server, &mut client);
        shell.get_popup(&mut server, &mut client, first, window);
        let second = shell.xdg_surface(&mut server, &mut client);
        shell.get_popup(&mut server, &mut client, second, first);
        assert_eq!(client.protocol_error(), None);
    }

    /// A toplevel window with the window geometry `geometry` (x, y, width, height). Returns the
    /// xdg_surface id.
    fn window_with_geometry(server: &mut Server, client: &mut RawClient, geometry: [i32; 4]) -> u32 {
        let shell = Shell::new(server, client);
        let window = shell.xdg_surface(server, client);
        let toplevel = client.next_new_id();
        client.send(window, GET_TOPLEVEL, &[toplevel]);
        client.send(window, SET_WINDOW_GEOMETRY, &geometry.map(|value| value as u32));
        server.roundtrip();
        window
    }

    #[test]
    fn a_window_geometry_with_a_size_of_0_or_less_is_refused() {
        for geometry in [[0, 0, 0, 10], [0, 0, 10, 0], [0, 0, -1, 10], [0, 0, 10, i32::MIN]] {
            let mut server = Server::new();
            let mut client = server.connect();
            let window = window_with_geometry(&mut server, &mut client, geometry);
            assert_eq!(
                client.protocol_error(),
                Some((window, INVALID_SIZE)),
                "{geometry:?}"
            );
        }
    }

    #[test]
    fn a_window_geometry_with_a_positive_size_is_accepted() {
        for geometry in [[0, 0, 1, 1], [-5, -5, 300, 200], [0, 0, i32::MAX, i32::MAX]] {
            let mut server = Server::new();
            let mut client = server.connect();
            window_with_geometry(&mut server, &mut client, geometry);
            assert_eq!(client.protocol_error(), None, "{geometry:?}");
        }
    }

    /// xdg_wm_base.error.role
    const ROLE: u32 = 0;
    /// wl_surface.destroy
    const SURFACE_DESTROY: u16 = 0;
    /// xdg_surface.destroy
    const XDG_SURFACE_DESTROY: u16 = 0;
    /// xdg_toplevel.destroy
    const TOPLEVEL_DESTROY: u16 = 0;
    /// wl_subcompositor.get_subsurface
    const GET_SUBSURFACE: u16 = 1;

    #[test]
    fn a_second_xdg_surface_for_a_surface_is_refused() {
        // A toplevel's surface: a second xdg_toplevel would be the second window of one surface.
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let (surface, window) = shell.surface_and_xdg_surface(&mut server, &mut client);
        let toplevel = client.next_new_id();
        client.send(window, GET_TOPLEVEL, &[toplevel]);
        server.roundtrip();
        shell.get_xdg_surface(&mut server, &mut client, shell.wm_base, surface);
        assert_eq!(client.protocol_error(), Some((shell.wm_base, ROLE)));

        // The same, without a role yet, and through another xdg_wm_base.
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let other_wm_base = client.bind("xdg_wm_base", 1);
        let (surface, _) = shell.surface_and_xdg_surface(&mut server, &mut client);
        shell.get_xdg_surface(&mut server, &mut client, other_wm_base, surface);
        assert_eq!(client.protocol_error(), Some((other_wm_base, ROLE)));

        // A popup's surface: a second xdg_popup could move the popups above it under the top of
        // another chain, deeper than the limit.
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        shell.chain(&mut server, &mut client, window, MAX_POPUP_DEPTH - 1);
        let (bottom_surface, bottom) = shell.surface_and_xdg_surface(&mut server, &mut client);
        shell.get_popup(&mut server, &mut client, bottom, window);
        shell.chain(&mut server, &mut client, bottom, MAX_POPUP_DEPTH - 2);
        assert_eq!(client.protocol_error(), None);
        shell.get_xdg_surface(&mut server, &mut client, shell.wm_base, bottom_surface);
        assert_eq!(client.protocol_error(), Some((shell.wm_base, ROLE)));
    }

    #[test]
    fn an_xdg_surface_for_a_surface_with_another_role_is_refused() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let subcompositor = client.bind("wl_subcompositor", 1);
        let parent = client.next_new_id();
        client.send(shell.compositor, CREATE_SURFACE, &[parent]);
        let surface = client.next_new_id();
        client.send(shell.compositor, CREATE_SURFACE, &[surface]);
        let subsurface = client.next_new_id();
        client.send(subcompositor, GET_SUBSURFACE, &[subsurface, surface, parent]);
        server.roundtrip();
        assert_eq!(client.protocol_error(), None);
        shell.get_xdg_surface(&mut server, &mut client, shell.wm_base, surface);
        assert_eq!(client.protocol_error(), Some((shell.wm_base, ROLE)));
    }

    #[test]
    fn a_surface_gets_an_xdg_surface_again_after_the_old_one_is_destroyed() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let (surface, window) = shell.surface_and_xdg_surface(&mut server, &mut client);
        let toplevel = client.next_new_id();
        client.send(window, GET_TOPLEVEL, &[toplevel]);
        client.send(toplevel, TOPLEVEL_DESTROY, &[]);
        client.send(window, XDG_SURFACE_DESTROY, &[]);
        server.roundtrip();
        let again = shell.get_xdg_surface(&mut server, &mut client, shell.wm_base, surface);
        let toplevel = client.next_new_id();
        client.send(again, GET_TOPLEVEL, &[toplevel]);
        server.roundtrip();
        assert_eq!(client.protocol_error(), None);
    }

    #[test]
    fn a_popup_whose_child_lost_its_surface_cannot_be_destroyed() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let window = shell.window(&mut server, &mut client);
        let (parent, parent_popup) = shell.popup(&mut server, &mut client, window);
        let (child_surface, child) = shell.surface_and_xdg_surface(&mut server, &mut client);
        shell.get_popup(&mut server, &mut client, child, parent);
        client.send(child_surface, SURFACE_DESTROY, &[]);
        server.roundtrip();
        assert_eq!(client.protocol_error(), None);
        client.send(parent_popup, POPUP_DESTROY, &[]);
        server.roundtrip();
        assert_eq!(
            client.protocol_error(),
            Some((shell.wm_base, NOT_THE_TOPMOST_POPUP))
        );
    }
}
