//! Scheduled tasks, through the Task Scheduler's own interface. An
//! administrator sees every task there, also one whose rights lock
//! administrators out, and can delete it; turning it off may be refused.

use anyhow::{Context, Result};
use windows::core::BSTR;
use windows::Win32::Foundation::VARIANT_FALSE;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::TaskScheduler::{IRegisteredTask, ITaskFolder, ITaskService, TaskScheduler, TASK_ENUM_HIDDEN};
use windows::Win32::System::Variant::VARIANT;

pub struct Task<'a> {
    folder: &'a ITaskFolder,
    task: IRegisteredTask,
    name: BSTR,
    /// `\Folder\Name`.
    pub path: String,
}

impl Task<'_> {
    pub fn xml(&self) -> Result<String> {
        Ok(unsafe { self.task.Xml() }?.to_string())
    }

    pub fn turn_off(&self) -> bool {
        unsafe { self.task.SetEnabled(VARIANT_FALSE) }.is_ok()
    }

    pub fn delete(&self) -> bool {
        unsafe { self.folder.DeleteTask(&self.name, 0) }.is_ok()
    }
}

/// Every task but those under `\Microsoft`, where a standard user can make
/// none. `problems` gets what could not be looked at.
pub fn for_each(problems: &mut Vec<String>, mut visit: impl FnMut(Task)) -> Result<()> {
    let initialised = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let result = walk(problems, &mut visit);
    if initialised.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

fn walk(problems: &mut Vec<String>, visit: &mut dyn FnMut(Task)) -> Result<()> {
    let root = unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER).context("opening the Task Scheduler")?;
        let none = VARIANT::default();
        service.Connect(&none, &none, &none, &none).context("connecting to the Task Scheduler")?;
        service.GetFolder(&BSTR::from("\\"))?
    };
    let mut folders = vec![root];
    while let Some(folder) = folders.pop() {
        let place = unsafe { folder.Path() }.map(|p| p.to_string()).unwrap_or_default();
        let mut look = || -> windows::core::Result<()> {
            unsafe {
                let tasks = folder.GetTasks(TASK_ENUM_HIDDEN.0)?;
                for index in 1..=tasks.Count()? {
                    let task = tasks.get_Item(&VARIANT::from(index))?;
                    let (name, path) = (task.Name()?, task.Path()?.to_string());
                    visit(Task { folder: &folder, task, name, path });
                }
                let below = folder.GetFolders(0)?;
                for index in 1..=below.Count()? {
                    let child = below.get_Item(&VARIANT::from(index))?;
                    if !child.Path()?.to_string().eq_ignore_ascii_case(r"\Microsoft") {
                        folders.push(child);
                    }
                }
                Ok(())
            }
        };
        if let Err(e) = look() {
            problems.push(format!("Could not look through the scheduled tasks in {place}: {}", e.message()));
        }
    }
    Ok(())
}
