//! A fake hypervisor node for target tests (P8-06): VMs with a state and a guest agent, disks that remember the hash
//! of the image written to them, and a record of every call. A dead agent makes a synced shutdown fail (unknown).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use kordlet_targets::hv::node::HvApi;

/// The fake node.
pub struct FakeHv {
    vms: Mutex<BTreeMap<u32, (String, String)>>,
    disks: Mutex<BTreeMap<(u32, String), String>>,
    calls: Mutex<Vec<String>>,
    corrupt: AtomicBool,
}

impl FakeHv {
    /// A node with `(vmid, state, agent)` VMs.
    pub fn new(vms: &[(u32, &str, &str)]) -> FakeHv {
        FakeHv {
            vms: Mutex::new(
                vms.iter()
                    .map(|(v, s, a)| (*v, (s.to_string(), a.to_string())))
                    .collect(),
            ),
            disks: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            corrupt: AtomicBool::new(false),
        }
    }

    /// From now on a write lands different bytes than the image's (the read-back differs).
    pub fn corrupt_writes(&self) {
        self.corrupt.store(true, Ordering::SeqCst);
    }

    /// The guest agent of `vmid` stops answering.
    pub fn kill_agent(&self, vmid: u32) {
        if let Some(vm) = self.vms.lock().unwrap().get_mut(&vmid) {
            vm.1 = "dead".into();
        }
    }

    /// Every mutating call so far.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }

    fn call(&self, what: String) {
        self.calls.lock().unwrap().push(what);
    }

    fn set_state(&self, vmid: u32, state: &str) -> Result<(), String> {
        let mut vms = self.vms.lock().unwrap();
        let vm = vms.get_mut(&vmid).ok_or("no such VM")?;
        vm.0 = state.into();
        Ok(())
    }
}

impl HvApi for FakeHv {
    fn inventory(&self) -> Result<Vec<(u32, String, String)>, String> {
        Ok(self
            .vms
            .lock()
            .unwrap()
            .iter()
            .map(|(v, (s, a))| (*v, s.clone(), a.clone()))
            .collect())
    }
    fn start(&self, vmid: u32) -> Result<(), String> {
        self.call(format!("start {vmid}"));
        self.set_state(vmid, "running")
    }
    fn shutdown_synced(&self, vmid: u32) -> Result<(), String> {
        self.call(format!("shutdown {vmid}"));
        let agent = self
            .vms
            .lock()
            .unwrap()
            .get(&vmid)
            .map(|v| v.1.clone())
            .unwrap_or_default();
        if agent != "ok" {
            return Err("the guest agent does not answer".into());
        }
        self.set_state(vmid, "stopped")
    }
    fn reset(&self, vmid: u32) -> Result<(), String> {
        self.call(format!("reset {vmid}"));
        self.set_state(vmid, "running")
    }
    fn snapshot(&self, vmid: u32, name: &str) -> Result<(), String> {
        self.call(format!("snapshot {vmid} {name}"));
        Ok(())
    }
    fn write_image(&self, vmid: u32, disk: &str, image: &str) -> Result<(), String> {
        self.call(format!("write {vmid} {disk}"));
        let mut bytes = std::fs::read(image).map_err(|e| e.to_string())?;
        if self.corrupt.load(Ordering::SeqCst) {
            bytes.push(0);
        }
        self.disks
            .lock()
            .unwrap()
            .insert((vmid, disk.to_string()), kordlet_types::hash::sha256_hex(&bytes));
        Ok(())
    }
    fn disk_sha256(&self, vmid: u32, disk: &str) -> Result<String, String> {
        self.disks
            .lock()
            .unwrap()
            .get(&(vmid, disk.to_string()))
            .cloned()
            .ok_or_else(|| "no such disk".into())
    }
    fn console(&self, vmid: u32) -> Result<String, String> {
        Ok(format!("console of {vmid}"))
    }
    fn reboot_host(&self) -> Result<(), String> {
        self.call("reboot".into());
        Ok(())
    }
}
