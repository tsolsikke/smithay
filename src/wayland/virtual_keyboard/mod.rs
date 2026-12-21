//! Utilities for virtual keyboard support
//!
//! This module provides you with utilities to handle virtual keyboard instances.
//! It can be used standalone to implement virtual keyboards or together with
//! an input method to pass through keys from the keyboard.
//!
//! ```
//! use smithay::{
//!     delegate_seat, delegate_virtual_keyboard_manager,
//! #   delegate_compositor
//! };
//! use smithay::input::{Seat, SeatState, SeatHandler, pointer::CursorImageStatus};
//! # use smithay::wayland::compositor::{CompositorHandler, CompositorState, CompositorClientState};
//! use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
//! use smithay::reexports::wayland_server::{Display, protocol::wl_surface::WlSurface};
//! # use smithay::reexports::wayland_server::Client;
//!
//! # struct State { seat_state: SeatState<Self> };
//!
//! delegate_seat!(State);
//! // Delegate virtual keyboard handling for State to VirtualKeyboardManagerState.
//! delegate_virtual_keyboard_manager!(State);
//!
//! # let mut display = Display::<State>::new().unwrap();
//! # let display_handle = display.handle();
//!
//! let seat_state = SeatState::<State>::new();
//!
//! // implement the required traits
//! impl SeatHandler for State {
//!     type KeyboardFocus = WlSurface;
//!     type PointerFocus = WlSurface;
//!     type TouchFocus = WlSurface;
//!     fn seat_state(&mut self) -> &mut SeatState<Self> {
//!         &mut self.seat_state
//!     }
//!     fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) { unimplemented!() }
//!     fn cursor_image(&mut self, seat: &Seat<Self>, image: CursorImageStatus) { unimplemented!() }
//! }
//!
//! // Add the seat state to your state, create manager global and add client filter
//! // to avoid untrusted clients requesting a new keyboard
//! VirtualKeyboardManagerState::new::<State, _>(&display_handle, |_client| true);
//!
//! # impl CompositorHandler for State {
//! #     fn compositor_state(&mut self) -> &mut CompositorState { unimplemented!() }
//! #     fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState { unimplemented!() }
//! #     fn commit(&mut self, surface: &WlSurface) {}
//! # }
//! # delegate_compositor!(State);
//! ```
//!

use wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
    zwp_virtual_keyboard_manager_v1::{self, ZwpVirtualKeyboardManagerV1},
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_server::{backend::GlobalId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New};

use crate::input::{Seat, SeatHandler};

use self::virtual_keyboard_handle::VirtualKeyboardHandle;

const MANAGER_VERSION: u32 = 1;

mod virtual_keyboard_handle;

pub use virtual_keyboard_handle::VirtualKeyboardUserData;

/// State of wp misc virtual keyboard protocol
#[derive(Debug)]
pub struct VirtualKeyboardManagerState {
    global: GlobalId,
}

/// Data associated with a VirtualKeyboardManager global.
#[allow(missing_debug_implementations)]
pub struct VirtualKeyboardManagerGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
}

fn create_global_with_filter<D, F>(display: &DisplayHandle, filter: F) -> GlobalId
where
    D: GlobalDispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerGlobalData> + 'static,
    F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
{
    let data = VirtualKeyboardManagerGlobalData {
        filter: Box::new(filter),
    };

    display.create_global::<D, ZwpVirtualKeyboardManagerV1, _>(MANAGER_VERSION, data)
}

impl VirtualKeyboardManagerState {
    /// Initialize a virtual keyboard manager global.
    pub fn new<D, F>(display: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerGlobalData>,
        D: Dispatch<ZwpVirtualKeyboardManagerV1, ()>,
        D: Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<D>>,
        D: SeatHandler,
        D: 'static,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let global = create_global_with_filter::<D, F>(display, filter);

        Self { global }
    }

    /// Get the id of ZwpVirtualKeyboardManagerV1 global
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}

impl<D> GlobalDispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerGlobalData, D>
    for VirtualKeyboardManagerState
where
    D: GlobalDispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerGlobalData>,
    D: Dispatch<ZwpVirtualKeyboardManagerV1, ()>,
    D: Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<D>>,
    D: SeatHandler,
    D: 'static,
{
    fn bind(
        _: &mut D,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpVirtualKeyboardManagerV1>,
        _: &VirtualKeyboardManagerGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, global_data: &VirtualKeyboardManagerGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D> Dispatch<ZwpVirtualKeyboardManagerV1, (), D> for VirtualKeyboardManagerState
where
    D: Dispatch<ZwpVirtualKeyboardManagerV1, ()>,
    D: Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<D>>,
    D: SeatHandler,
    D: 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _resource: &ZwpVirtualKeyboardManagerV1,
        request: zwp_virtual_keyboard_manager_v1::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwp_virtual_keyboard_manager_v1::Request::CreateVirtualKeyboard { seat, id } => {
                let seat = Seat::<D>::from_resource(&seat).unwrap();
                let user_data = seat.user_data();
                user_data.insert_if_missing(VirtualKeyboardHandle::default);
                let virtual_keyboard_handle = user_data.get::<VirtualKeyboardHandle>().unwrap();
                data_init.init(
                    id,
                    VirtualKeyboardUserData {
                        handle: virtual_keyboard_handle.clone(),
                        seat: seat.clone(),
                    },
                );
            }
            _ => unreachable!(),
        }
    }
}

#[allow(missing_docs)] //TODO
#[macro_export]
macro_rules! delegate_virtual_keyboard_manager {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        $crate::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1: $crate::wayland::virtual_keyboard::VirtualKeyboardManagerGlobalData
        ] => $crate::wayland::virtual_keyboard::VirtualKeyboardManagerState);

        $crate::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1: ()
        ] => $crate::wayland::virtual_keyboard::VirtualKeyboardManagerState);

        $crate::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1: $crate::wayland::virtual_keyboard::VirtualKeyboardUserData<Self>
        ] => $crate::wayland::virtual_keyboard::VirtualKeyboardManagerState);
    };
}

#[cfg(test)]
mod tests {
    //! These tests talk to the compositor side over a socket pair with hand-written wire messages,
    //! so that they need no Wayland client library.

    use std::{
        io::{IoSlice, Read, Write},
        mem::MaybeUninit,
        os::unix::{
            io::{AsFd, OwnedFd},
            net::UnixStream,
        },
        sync::Arc,
    };

    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    use wayland_server::{
        backend::{ClientData, ClientId, DisconnectReason},
        protocol::wl_surface::WlSurface,
        Display,
    };
    use xkbcommon::xkb;

    use super::*;
    use crate::{
        input::{keyboard::XkbConfig, SeatState},
        wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState},
    };

    struct State {
        compositor_state: CompositorState,
        seat_state: SeatState<Self>,
    }

    impl CompositorHandler for State {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor_state
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<TestClientData>().unwrap().compositor_state
        }
        fn commit(&mut self, _: &WlSurface) {}
    }

    impl SeatHandler for State {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = WlSurface;
        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seat_state
        }
    }

    crate::delegate_compositor!(State);
    crate::delegate_seat!(State);
    crate::delegate_virtual_keyboard_manager!(State);

    #[derive(Default)]
    struct TestClientData {
        compositor_state: CompositorClientState,
    }
    impl ClientData for TestClientData {
        fn initialized(&self, _: ClientId) {}
        fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
    }

    /// The compositor side: a display with a seat that has a keyboard, and the virtual keyboard
    /// global.
    struct Server {
        display: Display<State>,
        state: State,
    }

    impl Server {
        fn new() -> Self {
            let display = Display::<State>::new().unwrap();
            let dh = display.handle();
            let mut seat_state = SeatState::new();
            let mut seat = seat_state.new_wl_seat(&dh, "seat0");
            seat.add_keyboard(XkbConfig::default(), 200, 25).unwrap();
            VirtualKeyboardManagerState::new::<State, _>(&dh, |_| true);
            let state = State {
                compositor_state: CompositorState::new::<State>(&dh),
                seat_state,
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
            client.send(1, 1, &[registry], None);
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

        /// Sends a message, with `fd` (if any) as its fd argument.
        fn send(&mut self, object: u32, opcode: u16, args: &[u32], fd: Option<&OwnedFd>) {
            let args: Vec<u8> = args.iter().flat_map(|arg| arg.to_ne_bytes()).collect();
            let size = (8 + args.len()) as u32;
            let mut message = Vec::new();
            message.extend_from_slice(&object.to_ne_bytes());
            message.extend_from_slice(&((size << 16) | opcode as u32).to_ne_bytes());
            message.extend_from_slice(&args);
            match fd {
                None => self.stream.write_all(&message).unwrap(),
                Some(fd) => {
                    let fds = [fd.as_fd()];
                    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                    let mut control = SendAncillaryBuffer::new(&mut space);
                    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
                    let sent = rustix::net::sendmsg(
                        &self.stream,
                        &[IoSlice::new(&message)],
                        &mut control,
                        SendFlags::empty(),
                    )
                    .unwrap();
                    assert_eq!(sent, message.len());
                }
            }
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
            self.send(2, 0, &args, None);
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

    /// zwp_virtual_keyboard_manager_v1.create_virtual_keyboard
    const CREATE_VIRTUAL_KEYBOARD: u16 = 0;
    /// zwp_virtual_keyboard_v1.keymap
    const KEYMAP: u16 = 0;
    /// zwp_virtual_keyboard_v1.key
    const KEY: u16 = 1;
    /// zwp_virtual_keyboard_v1.error.no_keymap
    const NO_KEYMAP: u32 = 0;
    /// wl_keyboard.keymap_format.xkb_v1
    const XKB_V1: u32 = 1;

    /// A virtual keyboard on a new client. Returns the client and the virtual keyboard id.
    fn virtual_keyboard(server: &mut Server) -> (RawClient, u32) {
        let mut client = server.connect();
        let seat = client.bind("wl_seat", 1);
        let manager = client.bind("zwp_virtual_keyboard_manager_v1", 1);
        let keyboard = client.next_new_id();
        client.send(manager, CREATE_VIRTUAL_KEYBOARD, &[seat, keyboard], None);
        server.roundtrip();
        assert_eq!(client.protocol_error(), None);
        (client, keyboard)
    }

    /// A memfd with a keymap that compiles, ending with a NUL. Returns it and its length.
    fn keymap_file() -> (OwnedFd, usize) {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap =
            xkb::Keymap::new_from_names(&context, "", "", "", "", None, xkb::COMPILE_NO_FLAGS).unwrap();
        let mut text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).into_bytes();
        text.push(0);
        let fd = rustix::fs::memfd_create("keymap", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::io::write(&fd, &text).unwrap();
        (fd, text.len())
    }

    /// Sends a keymap of `size` bytes, then a key: whether the key was refused with no_keymap
    /// (that is, whether the keymap was ignored).
    fn key_is_refused_after_a_keymap_of_size(size: impl Fn(usize) -> usize) -> bool {
        let mut server = Server::new();
        let (mut client, keyboard) = virtual_keyboard(&mut server);
        let (fd, len) = keymap_file();
        client.send(keyboard, KEYMAP, &[XKB_V1, size(len) as u32], Some(&fd));
        server.roundtrip();
        assert_eq!(client.protocol_error(), None);
        client.send(keyboard, KEY, &[0, 30, 1], None);
        server.roundtrip();
        match client.protocol_error() {
            None => false,
            Some(error) => {
                assert_eq!(error, (keyboard, NO_KEYMAP));
                true
            }
        }
    }

    #[test]
    fn a_keymap_with_a_size_of_0_is_ignored() {
        assert!(key_is_refused_after_a_keymap_of_size(|_| 0));
    }

    #[test]
    fn a_keymap_with_a_size_past_the_end_of_the_file_is_ignored() {
        assert!(key_is_refused_after_a_keymap_of_size(|len| len + 1));
        assert!(key_is_refused_after_a_keymap_of_size(|len| len + 65536));
    }

    #[test]
    fn a_keymap_with_the_size_of_the_file_is_used() {
        assert!(!key_is_refused_after_a_keymap_of_size(|len| len));
    }
}
