//! A leased XInput2 master pair for one desktop stream. Never attach or
//! reassign the user's physical devices, or change another client's pointer.
use super::{backend, InputError, RustConnection};
use x11rb::{
    connection::Connection,
    protocol::xinput::{
        ChangeMode, ConnectionExt as _, DeviceType, HierarchyChange, HierarchyChangeData,
        HierarchyChangeDataAddMaster, HierarchyChangeDataRemoveMaster,
    },
};

pub(super) fn supported(conn: &RustConnection) -> bool {
    conn.xinput_xi_query_version(2, 0)
        .ok()
        .and_then(|request| request.reply().ok())
        .is_some_and(|version| version.major_version >= 2)
}

pub(super) struct Master {
    conn: RustConnection,
    name: String,
    id: Option<u16>,
    removed: bool,
}

impl Master {
    pub(super) fn open(display: &str, root: u32) -> Result<Self, InputError> {
        let (conn, index) = x11rb::connect(Some(display)).map_err(backend)?;
        if conn.setup().roots[index].root != root || !supported(&conn) {
            return Err(backend("XInput2 is unavailable for the captured desktop"));
        }
        let name = format!("Eclipse-{}", uuid::Uuid::new_v4().simple());
        let add = HierarchyChange {
            len: 2 + name.len().div_ceil(4) as u16,
            data: HierarchyChangeData::AddMaster(HierarchyChangeDataAddMaster {
                send_core: true,
                enable: true,
                name: name.as_bytes().to_vec(),
            }),
        };
        conn.xinput_xi_change_hierarchy(&[add])
            .map_err(backend)?
            .check()
            .map_err(backend)?;
        // From here Drop also covers failure between creation and binding.
        let mut master = Self {
            conn,
            name: format!("{name} pointer"),
            id: None,
            removed: false,
        };
        let id = master
            .lookup()?
            .ok_or_else(|| backend("XInput2 did not create a pointer"))?;
        master.id = Some(id);
        master
            .conn
            .xinput_xi_set_client_pointer(0, id)
            .map_err(backend)?
            .check()
            .map_err(backend)?;
        master.connection()?;
        Ok(master)
    }

    fn lookup(&self) -> Result<Option<u16>, InputError> {
        // XIAllMasterDevices. Numeric IDs alone can be recycled by the server.
        let devices = self
            .conn
            .xinput_xi_query_device(1u16)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(devices
            .infos
            .iter()
            .find(|info| {
                info.type_ == DeviceType::MASTER_POINTER && info.name == self.name.as_bytes()
            })
            .map(|info| info.deviceid))
    }

    pub(super) fn connection(&self) -> Result<&RustConnection, InputError> {
        let current = self
            .conn
            .xinput_xi_get_client_pointer(0)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        if !current.set || Some(current.deviceid) != self.id {
            return Err(backend("XInput2 pointer assignment changed"));
        }
        Ok(&self.conn)
    }

    pub(super) fn remove(&mut self) -> Result<(), InputError> {
        if self.removed {
            return Ok(());
        }
        if let Some(deviceid) = self
            .lookup()?
            .filter(|id| self.id.is_none_or(|own| own == *id))
        {
            let remove = HierarchyChange {
                len: 3,
                data: HierarchyChangeData::RemoveMaster(HierarchyChangeDataRemoveMaster {
                    deviceid,
                    return_mode: ChangeMode::FLOAT,
                    return_pointer: 0,
                    return_keyboard: 0,
                }),
            };
            self.conn
                .xinput_xi_change_hierarchy(&[remove])
                .map_err(backend)?
                .check()
                .map_err(backend)?;
        }
        self.removed = true;
        Ok(())
    }
}

impl Drop for Master {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            tracing::warn!(%error, "cannot remove collaboration pointer");
        }
    }
}
