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
        shell::xdg::{PopupState, XdgShellState, XDG_POPUP_ROLE, XDG_TOPLEVEL_ROLE},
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

                let parent_surface = parent.map(|parent| {
                    let parent_data = parent.data::<XdgSurfaceUserData>().unwrap();
                    parent_data.wl_surface.clone()
                });

                // We now can assign a role to the surface
                let surface = &data.wl_surface;
                let shell = &data.wm_base;

                // A popup that is its own parent, or the parent of one of its ancestors, would make
                // the parent chain a cycle, and walking it (find_popup_root_surface and the like)
                // would never end.
                if parent_surface
                    .as_ref()
                    .is_some_and(|parent| is_in_parent_chain(surface, parent))
                {
                    shell.post_error(
                        xdg_wm_base::Error::InvalidPopupParent,
                        "the parent of a popup must not be the popup itself or one of its children",
                    );
                    return;
                }

                let attributes = XdgPopupSurfaceRoleAttributes {
                    parent: parent_surface,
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

/// Whether `surface` is `parent` or one of the popup parents above it.
///
/// The parent chain that already exists has no cycle (this check keeps it so), so the walk ends.
fn is_in_parent_chain(surface: &wl_surface::WlSurface, parent: &wl_surface::WlSurface) -> bool {
    let mut current = Some(parent.clone());
    while let Some(ancestor) = current {
        if ancestor == *surface {
            return true;
        }
        if compositor::get_role(&ancestor) != Some(XDG_POPUP_ROLE) {
            return false;
        }
        current = compositor::with_states(&ancestor, |states| {
            states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .and_then(|data| data.lock().unwrap().parent.clone())
        });
    }
    false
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
            let surface = client.next_new_id();
            client.send(self.compositor, CREATE_SURFACE, &[surface]);
            let xdg_surface = client.next_new_id();
            client.send(self.wm_base, GET_XDG_SURFACE, &[xdg_surface, surface]);
            server.roundtrip();
            xdg_surface
        }

        /// xdg_surface.get_popup with the parent `parent` (an xdg_surface id).
        fn get_popup(&self, server: &mut Server, client: &mut RawClient, xdg_surface: u32, parent: u32) {
            let popup = client.next_new_id();
            client.send(xdg_surface, GET_POPUP, &[popup, parent, self.positioner]);
            server.roundtrip();
        }
    }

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
    fn popups_that_would_be_parents_of_each_other_are_refused() {
        let mut server = Server::new();
        let mut client = server.connect();
        let shell = Shell::new(&mut server, &mut client);
        let first = shell.xdg_surface(&mut server, &mut client);
        let second = shell.xdg_surface(&mut server, &mut client);
        // The second has no role yet, so the first popup is still fine.
        shell.get_popup(&mut server, &mut client, first, second);
        assert_eq!(client.protocol_error(), None);
        // Now the second would be a child of the first and its parent at the same time.
        shell.get_popup(&mut server, &mut client, second, first);
        assert_eq!(
            client.protocol_error(),
            Some((shell.wm_base, INVALID_POPUP_PARENT))
        );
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
}
