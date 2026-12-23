//! Scheduled tasks, through the Task Scheduler's own interface. An
//! administrator sees every task there, also one whose rights lock
//! administrators out, and can delete it; turning it off may be refused.

use anyhow::{Context, Result};
use windows::core::BSTR;
use windows::Win32::Foundation::{E_ACCESSDENIED, VARIANT_FALSE};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::TaskScheduler::{IRegisteredTask, ITaskFolder, ITaskService, TaskScheduler};
use windows::Win32::System::Variant::VARIANT;

pub struct Task<'a> {
    folder: &'a ITaskFolder,
    /// `None` when its rights keep even administrators from opening it.
    task: Option<IRegisteredTask>,
    name: BSTR,
    /// `\Folder\Name`.
    pub path: String,
}

impl Task<'_> {
    /// `None` when the task cannot be opened.
    pub fn xml(&self) -> Option<Result<String>> {
        self.task.as_ref().map(|task| Ok(unsafe { task.Xml() }?.to_string()))
    }

    pub fn turn_off(&self) -> bool {
        self.task.as_ref().is_some_and(|task| unsafe { task.SetEnabled(VARIANT_FALSE) }.is_ok())
    }

    pub fn delete(&self) -> bool {
        unsafe { self.folder.DeleteTask(&self.name, 0) }.is_ok()
    }
}

/// Visit the named tasks (`\\Folder\\Name`). `problems` gets what could not be
/// opened. Connecting to the scheduler costs time, so ask only for tasks.
pub fn visit(paths: &[String], problems: &mut Vec<String>, mut visit: impl FnMut(Task)) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let initialised = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let result = open(paths, problems, &mut visit);
    if initialised.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

fn open(paths: &[String], problems: &mut Vec<String>, visit: &mut dyn FnMut(Task)) -> Result<()> {
    let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }.context("opening the Task Scheduler")?;
    let none = VARIANT::default();
    unsafe { service.Connect(&none, &none, &none, &none) }.context("connecting to the Task Scheduler")?;
    for path in paths {
        let (place, name) = path.rsplit_once('\\').unwrap_or(("", path));
        let name = BSTR::from(name);
        let found = unsafe { service.GetFolder(&BSTR::from(if place.is_empty() { "\\" } else { place })) }.and_then(|folder| {
            match unsafe { folder.GetTask(&name) } {
                Ok(task) => Ok((folder, Some(task))),
                // There, and administrators are locked out: it can still be deleted.
                Err(e) if e.code() == E_ACCESSDENIED => Ok((folder, None)),
                Err(e) => Err(e),
            }
        });
        match found {
            Ok((folder, task)) => visit(Task { folder: &folder, task, name, path: path.clone() }),
            Err(e) => problems.push(format!("Could not open the scheduled task {path}: {}", e.message())),
        }
    }
    Ok(())
}
