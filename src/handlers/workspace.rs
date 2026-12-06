//! `ext_workspace_manager_v1`: workspace list for the Luna panel.
//!
//! Each bound manager gets one group and one handle per workspace. Activating a
//! handle switches the compositor workspace, which makes the panel dots fully
//! functional instead of decorative.
//!
//! `ext_workspace_manager_v1` — lista przestrzeni roboczych dla paska Luny.
//! Każdy klient dostaje grupę i po jednym uchwycie na przestrzeń; żądanie
//! `activate` przełącza przestrzeń w kompozytorze, więc kropki w pasku działają.

use smithay::reexports::{
    wayland_protocols::ext::workspace::v1::server::{
        ext_workspace_group_handle_v1 as group, ext_workspace_handle_v1 as workspace,
        ext_workspace_manager_v1 as manager,
    },
    wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    },
};
use smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_group_handle_v1::GroupCapabilities;
use smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_handle_v1::{
    State as WsState, WorkspaceCapabilities,
};

use crate::{
    state::{Backend, SeleneState},
    wm::workspace::switch_workspace,
};

/// Resources handed out for `ext_workspace_manager_v1`.
///
/// Zasoby wydane klientom w ramach `ext_workspace_manager_v1`.
#[derive(Debug, Default)]
pub struct WorkspaceProtocol {
    managers: Vec<manager::ExtWorkspaceManagerV1>,
    groups: Vec<group::ExtWorkspaceGroupHandleV1>,
    handles: Vec<workspace::ExtWorkspaceHandleV1>,
}

impl WorkspaceProtocol {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<manager::ExtWorkspaceManagerV1, ()>
            + Dispatch<manager::ExtWorkspaceManagerV1, ()>
            + Dispatch<group::ExtWorkspaceGroupHandleV1, ()>
            + Dispatch<workspace::ExtWorkspaceHandleV1, usize>
            + 'static,
    {
        dh.create_global::<D, manager::ExtWorkspaceManagerV1, ()>(1, ());
        Self::default()
    }
}

impl<BackendData: Backend> GlobalDispatch<manager::ExtWorkspaceManagerV1, ()>
    for SeleneState<BackendData>
{
    fn bind(
        state: &mut Self,
        handle: &DisplayHandle,
        _client: &Client,
        resource: New<manager::ExtWorkspaceManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let mgr = data_init.init(resource, ());
        announce(state, handle, &mgr);
        state.workspace_protocol.managers.push(mgr);
    }
}

impl<BackendData: Backend> Dispatch<manager::ExtWorkspaceManagerV1, ()>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &manager::ExtWorkspaceManagerV1,
        request: manager::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            // We send updates immediately, so `commit` has nothing to do.
            //
            // Zmiany wysyłamy od razu, więc `commit` nic nie robi.
            manager::Request::Commit => {}
            manager::Request::Stop => {
                let manager_id = resource.id();
                let client_id = resource.client().map(|client| client.id());
                state
                    .workspace_protocol
                    .managers
                    .retain(|candidate| candidate.id() != manager_id);
                if let Some(client_id) = client_id {
                    state.workspace_protocol.groups.retain(|candidate| {
                        candidate.client().map(|c| c.id()) != Some(client_id.clone())
                    });
                    state.workspace_protocol.handles.retain(|candidate| {
                        candidate.client().map(|c| c.id()) != Some(client_id.clone())
                    });
                }
            }
            _ => {}
        }
    }
}

impl<BackendData: Backend> Dispatch<group::ExtWorkspaceGroupHandleV1, ()>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &group::ExtWorkspaceGroupHandleV1,
        request: group::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            // The compositor owns the fixed set of workspaces; clients cannot
            // create new ones through this protocol.
            //
            // Zestaw przestrzeni należy do kompozytora; klient nie tworzy nowych.
            group::Request::CreateWorkspace { .. } => {}
            group::Request::Destroy => {
                let id = resource.id();
                state
                    .workspace_protocol
                    .groups
                    .retain(|candidate| candidate.id() != id);
            }
            _ => {}
        }
    }
}

impl<BackendData: Backend> Dispatch<workspace::ExtWorkspaceHandleV1, usize>
    for SeleneState<BackendData>
{
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &workspace::ExtWorkspaceHandleV1,
        request: workspace::Request,
        index: &usize,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            workspace::Request::Activate => switch_workspace(state, *index),
            // Deactivate/assign/remove are outside the fixed workspace model.
            //
            // Dezaktywacja/przypisanie/usunięcie są poza stałym modelem.
            workspace::Request::Deactivate
            | workspace::Request::Assign { .. }
            | workspace::Request::Remove => {}
            workspace::Request::Destroy => {
                let id = Resource::id(resource);
                state
                    .workspace_protocol
                    .handles
                    .retain(|candidate| Resource::id(candidate) != id);
            }
            _ => {}
        }
    }
}

/// Announces the group and every workspace to a fresh manager.
///
/// Zgłasza nowemu menedżerowi grupę i wszystkie przestrzenie.
fn announce<BackendData: Backend>(
    state: &mut SeleneState<BackendData>,
    display: &DisplayHandle,
    mgr: &manager::ExtWorkspaceManagerV1,
) {
    let Some(client) = mgr.client() else {
        return;
    };
    let Ok(group) = client
        .create_resource::<group::ExtWorkspaceGroupHandleV1, (), SeleneState<BackendData>>(
            display,
            1,
            (),
        )
    else {
        return;
    };
    let _ = mgr.send_event(manager::Event::WorkspaceGroup {
        workspace_group: group.clone(),
    });
    let _ = group.send_event(group::Event::Capabilities {
        capabilities: WEnum::<GroupCapabilities>::Unknown(0),
    });

    let count = state.workspace_layout.count();
    let current = state.current_workspace;
    for index in 0..count {
        if let Some(handle) = create_handle(state, display, &client, index) {
            let _ = mgr.send_event(manager::Event::Workspace {
                workspace: handle.clone(),
            });
            send_workspace_details(state, &handle, index, current);
            let _ = group.send_event(group::Event::WorkspaceEnter {
                workspace: handle.clone(),
            });
            state.workspace_protocol.handles.push(handle);
        }
    }
    state.workspace_protocol.groups.push(group);
    let _ = mgr.send_event(manager::Event::Done);
}

/// Re-creates or removes handles after the workspace count changed.
///
/// Tworzy lub usuwa uchwyty po zmianie liczby przestrzeni.
pub fn sync_handles<BackendData: Backend>(state: &mut SeleneState<BackendData>) {
    let display = state.display_handle.clone();
    let count = state.workspace_layout.count();
    let current = state.current_workspace;

    let removed: Vec<_> = state
        .workspace_protocol
        .handles
        .iter()
        .filter(|handle| handle.data::<usize>().is_some_and(|index| *index >= count))
        .cloned()
        .collect();
    for handle in &removed {
        let _ = handle.send_event(workspace::Event::Removed);
    }
    state
        .workspace_protocol
        .handles
        .retain(|handle| handle.data::<usize>().is_some_and(|index| *index < count));

    let managers = state.workspace_protocol.managers.clone();
    let groups = state.workspace_protocol.groups.clone();
    for manager in managers {
        let Some(client) = manager.client() else {
            continue;
        };
        let client_id = client.id();
        let Some(group) = groups
            .iter()
            .find(|group| group.client().map(|c| c.id()) == Some(client_id.clone()))
            .cloned()
        else {
            continue;
        };

        let existing: Vec<usize> = state
            .workspace_protocol
            .handles
            .iter()
            .filter(|handle| handle.client().map(|c| c.id()) == Some(client_id.clone()))
            .filter_map(|handle| handle.data::<usize>().copied())
            .collect();
        for index in 0..count {
            if existing.contains(&index) {
                continue;
            }
            if let Some(handle) = create_handle(state, &display, &client, index) {
                let _ = manager.send_event(manager::Event::Workspace {
                    workspace: handle.clone(),
                });
                send_workspace_details(state, &handle, index, current);
                let _ = group.send_event(group::Event::WorkspaceEnter {
                    workspace: handle.clone(),
                });
                state.workspace_protocol.handles.push(handle);
            }
        }
        let _ = manager.send_event(manager::Event::Done);
    }

    broadcast_states(state);
}

/// Sends the active flag to every handle after a workspace switch.
///
/// Wysyła znacznik aktywnej przestrzeni po przełączeniu.
pub fn broadcast_states<BackendData: Backend>(state: &SeleneState<BackendData>) {
    let current = state.current_workspace;
    for handle in &state.workspace_protocol.handles {
        if let Some(&index) = handle.data::<usize>() {
            let _ = handle.send_event(workspace::Event::State {
                state: workspace_state(index, current),
            });
        }
    }
}

/// Sends new names to every handle after a rename.
///
/// Wysyła nowe nazwy po zmianie nazwy przestrzeni.
pub fn broadcast_names<BackendData: Backend>(state: &SeleneState<BackendData>) {
    for handle in &state.workspace_protocol.handles {
        if let Some(&index) = handle.data::<usize>() {
            let _ = handle.send_event(workspace::Event::Name {
                name: state.workspace_layout.name(index),
            });
        }
    }
}

fn create_handle<BackendData: Backend>(
    _state: &mut SeleneState<BackendData>,
    display: &DisplayHandle,
    client: &Client,
    index: usize,
) -> Option<workspace::ExtWorkspaceHandleV1> {
    client
        .create_resource::<workspace::ExtWorkspaceHandleV1, usize, SeleneState<BackendData>>(
            display, 1, index,
        )
        .ok()
}

fn send_workspace_details<BackendData: Backend>(
    state: &SeleneState<BackendData>,
    handle: &workspace::ExtWorkspaceHandleV1,
    index: usize,
    current: usize,
) {
    let _ = handle.send_event(workspace::Event::Id {
        id: format!("ws{}", index + 1),
    });
    let _ = handle.send_event(workspace::Event::Name {
        name: state.workspace_layout.name(index),
    });
    let _ = handle.send_event(workspace::Event::Coordinates {
        coordinates: Vec::new(),
    });
    let _ = handle.send_event(workspace::Event::Capabilities {
        capabilities: WEnum::Value(WorkspaceCapabilities::Activate),
    });
    let _ = handle.send_event(workspace::Event::State {
        state: workspace_state(index, current),
    });
}

fn workspace_state(index: usize, current: usize) -> WEnum<WsState> {
    if index == current {
        WEnum::Value(WsState::Active)
    } else {
        WEnum::Unknown(0)
    }
}
