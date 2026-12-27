use super::*;

/// An immutable snapshot of the executable definitions a scheduler can run.
///
/// Upstream resolves definitions from a registry snapshot. That registry
/// (`crate::harness::registry`) holds *metadata* tasks; the scheduler
/// needs the executable erasure ([`ErasedTask`]), so it keeps its own
/// catalogue. A host bridges the two by installing its registry's tasks here.
#[derive(Clone, Default)]
pub struct TaskCatalogue {
    pub(crate) tasks: Arc<BTreeMap<String, Arc<dyn ErasedTask>>>,
    /// The extension that installed each definition, by task name. Absent for
    /// a built-in task.
    pub(crate) installers: Arc<BTreeMap<String, String>>,
}

impl std::fmt::Debug for TaskCatalogue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskCatalogue")
            .field("tasks", &self.tasks.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl TaskCatalogue {
    /// Build a catalogue from executable definitions. A later definition with
    /// the same name replaces an earlier one.
    #[must_use]
    pub fn new(tasks: Vec<Task>) -> Self {
        Self::from_erased(tasks.into_iter().map(Task::erased).collect())
    }

    /// Build a catalogue from already-erased definitions.
    #[must_use]
    pub fn from_erased(tasks: Vec<Arc<dyn ErasedTask>>) -> Self {
        Self::from_installations(tasks.into_iter().map(|task| (task, None)).collect())
    }

    /// Build a catalogue from erased definitions, each with the extension that
    /// installed it (`None` for a built-in task).
    ///
    /// The installer is what a task's reports name as the code that ran
    /// (upstream `installerOf`).
    #[must_use]
    pub fn from_installations(installations: Vec<(Arc<dyn ErasedTask>, Option<String>)>) -> Self {
        let mut tasks = BTreeMap::new();
        let mut installers = BTreeMap::new();
        for (task, extension) in installations {
            let name = task.name().to_owned();
            if let Some(extension) = extension {
                installers.insert(name.clone(), extension);
            } else {
                installers.remove(&name);
            }
            tasks.insert(name, task);
        }
        Self {
            tasks: Arc::new(tasks),
            installers: Arc::new(installers),
        }
    }

    /// The definition registered under `name`.
    #[must_use]
    pub fn task(&self, name: &str) -> Option<Arc<dyn ErasedTask>> {
        self.tasks.get(name).cloned()
    }

    /// The extension that installed the definition under `name`, when known.
    #[must_use]
    pub fn installer(&self, name: &str) -> Option<&str> {
        self.installers.get(name).map(String::as_str)
    }

    /// Every defined task, in name order.
    #[must_use]
    pub fn tasks(&self) -> Vec<Arc<dyn ErasedTask>> {
        self.tasks.values().cloned().collect()
    }

    /// A process-local identity for the definition under `name`, or `0`.
    ///
    /// Upstream compares definition *objects* to decide whether a failed
    /// migration or an outdated definition should be reconsidered. The pointer
    /// of the shared erasure is the Rust equivalent: a reinstall builds a new
    /// `Arc`, so the pointer changes.
    #[must_use]
    pub fn identity(&self, name: &str) -> usize {
        self.tasks
            .get(name)
            .map_or(0, |task| Arc::as_ptr(task) as *const () as usize)
    }
}

/// A live, replaceable catalogue with change listeners.
///
/// Installing tasks replaces the snapshot synchronously and notifies listeners,
/// which the scheduler uses to reconsider blocked tasks (spec §5.4: a catalogue
/// change is what lets a blocked task run).
/// A catalogue change listener.
pub type CatalogueListener = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct CatalogueHandle {
    pub(crate) inner: Arc<RwLock<TaskCatalogue>>,
    pub(crate) listeners: Arc<Mutex<Vec<CatalogueListener>>>,
}

impl std::fmt::Debug for CatalogueHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogueHandle").finish_non_exhaustive()
    }
}

impl CatalogueHandle {
    /// A handle over `tasks`.
    #[must_use]
    pub fn new(tasks: Vec<Task>) -> Self {
        Self::from_catalogue(TaskCatalogue::new(tasks))
    }

    /// A handle over an existing snapshot.
    #[must_use]
    pub fn from_catalogue(catalogue: TaskCatalogue) -> Self {
        Self {
            inner: Arc::new(RwLock::new(catalogue)),
            listeners: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The current snapshot.
    #[must_use]
    pub fn snapshot(&self) -> TaskCatalogue {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Add or replace definitions by name.
    ///
    /// The definitions carry no installer, so reports cannot name extension
    /// code that runs them. A host installing through an extension uses
    /// [`CatalogueHandle::install_from`] instead.
    pub fn install(&self, tasks: Vec<Task>) {
        self.install_with(tasks, None);
    }

    /// Add or replace definitions by name, recording `extension` as the
    /// installer of each (upstream installs a task definition through its
    /// extension).
    pub fn install_from(&self, extension: impl AsRef<str>, tasks: Vec<Task>) {
        self.install_with(tasks, Some(extension.as_ref()));
    }

    pub(crate) fn install_with(&self, tasks: Vec<Task>, extension: Option<&str>) {
        let current = self.snapshot();
        let mut merged: Vec<(Arc<dyn ErasedTask>, Option<String>)> = current
            .tasks()
            .into_iter()
            .map(|task| {
                let installer = current.installer(task.name()).map(str::to_owned);
                (task, installer)
            })
            .collect();
        for task in tasks {
            let name = task.definition().name.clone();
            merged.retain(|(held, _)| held.name() != name.as_str());
            merged.push((task.erased(), extension.map(str::to_owned)));
        }
        self.publish(TaskCatalogue::from_installations(merged));
    }

    /// Replace the catalogue wholesale.
    pub fn replace(&self, catalogue: TaskCatalogue) {
        self.publish(catalogue);
    }

    pub(crate) fn publish(&self, catalogue: TaskCatalogue) {
        *self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = catalogue;
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for listener in listeners {
            listener();
        }
    }

    /// Call `listener` after every publication.
    pub fn subscribe(&self, listener: CatalogueListener) {
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(listener);
    }
}
