//! One-shot remote file operations: delete, rename, create, change
//! permissions. Trees are walked with an explicit stack and symbolic links
//! are never followed.

use super::{EntryKind, RemoteOperation, RemotePath, SftpError, client::RemoteFs};
use anyhow::{Result, bail};
use futures::future::BoxFuture;

/// What running a command gave: how it ended and what it said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub exit: Option<u32>,
    pub stdout: String,
    pub stderr: String,
}

/// A connection that can run a command for an operation that needs one.
pub(crate) trait CommandRunner {
    fn run(&self, command: String) -> BoxFuture<'static, Result<CommandOutput>>;
}

pub(crate) async fn run<F: RemoteFs>(fs: &F, operation: &RemoteOperation) -> Result<()> {
    match operation {
        RemoteOperation::Delete { paths } => {
            for path in paths {
                delete_tree(fs, path).await?;
            }
            Ok(())
        }
        RemoteOperation::Rename { from, to } => {
            if fs.metadata(to).await?.is_some() {
                bail!(SftpError::Exists {
                    name: to.file_name().into()
                });
            }
            fs.rename(from, to).await
        }
        RemoteOperation::CreateDirectory { path } => {
            if fs.metadata(path).await?.is_some() {
                bail!(SftpError::Exists {
                    name: path.file_name().into()
                });
            }
            fs.mkdir(path).await
        }
        RemoteOperation::CreateDirectories { path } => {
            let mut missing = Vec::new();
            let mut current = path.clone();
            loop {
                match fs.stat(&current).await? {
                    Some(metadata) if metadata.kind() == EntryKind::Directory => break,
                    Some(_) => bail!(SftpError::NotAFolder {
                        path: current.to_string()
                    }),
                    None if current.is_root() => break,
                    None => {
                        let parent = current.parent();
                        missing.push(current);
                        current = parent;
                    }
                }
            }
            for directory in missing.iter().rev() {
                fs.mkdir(directory).await?;
            }
            Ok(())
        }
        RemoteOperation::CreateFile { path } => {
            let handle = fs.open(path, true).await?;
            fs.close(&handle).await
        }
        RemoteOperation::Archive { .. } => bail!(SftpError::CommandUnsupported),
        RemoteOperation::SetPermissions {
            paths,
            edit,
            recursive,
            add_x_to_dirs,
        } => {
            // Parents first, so a change that grants access lets the walk in.
            let mut stack: Vec<RemotePath> = paths.iter().rev().cloned().collect();
            while let Some(path) = stack.pop() {
                let Some(metadata) = fs.metadata(&path).await? else {
                    continue;
                };
                let is_dir = metadata.kind() == EntryKind::Directory;
                if metadata.kind() == EntryKind::Symlink {
                    continue;
                }
                if let Some(mode) = metadata.permissions() {
                    let next = edit.apply(mode, is_dir, *add_x_to_dirs);
                    if next != mode {
                        fs.set_permissions(&path, next & 0o7777).await?;
                    }
                }
                if *recursive && is_dir {
                    let mut children = fs.read_dir(&path).await?;
                    children.sort_by(|a, b| b.name().cmp(a.name()));
                    for child in children {
                        stack.push(path.join(child.name())?);
                    }
                }
            }
            Ok(())
        }
    }
}

/// Create `name` from `names` in `directory` with the server's `tar` and
/// `gzip`. Fails rather than replacing an existing archive.
pub(crate) async fn archive<F: RemoteFs, C: CommandRunner>(
    fs: &F,
    commands: &C,
    operation: &RemoteOperation,
) -> Result<()> {
    let RemoteOperation::Archive {
        directory,
        names,
        name,
    } = operation
    else {
        bail!(SftpError::CommandUnsupported);
    };
    if names.is_empty() || !directory.as_str().starts_with('/') {
        bail!(SftpError::RemotePathInvalid);
    }
    for selected in names {
        directory.join(selected)?;
    }
    let archive = directory.join(name)?;
    if fs.metadata(&archive).await?.is_some() {
        bail!(SftpError::Exists { name: name.clone() });
    }
    let temporary = directory.join(&format!(".shelllf-archive-{}", uuid::Uuid::new_v4()))?;
    fs.mkdir(&temporary).await?;
    let partial = temporary.join("archive.tar.gz")?;
    let result = async {
        let output = commands
            .run(archive_command(directory, &partial, names))
            .await?;
        if output.exit != Some(0) {
            let reason = if output.stderr.trim().is_empty() {
                output.stdout.trim().to_string()
            } else {
                output.stderr.trim().to_string()
            };
            let reason = if reason.is_empty() {
                format!("tar exited with {:?}", output.exit)
            } else {
                reason
            };
            bail!(SftpError::ArchiveFailed { reason });
        }
        match fs.metadata(&partial).await? {
            Some(metadata) if metadata.kind() == EntryKind::File => {}
            _ => bail!(SftpError::ArchiveFailed {
                reason: "tar finished but the archive is missing".into(),
            }),
        }
        if fs.metadata(&archive).await?.is_some() {
            bail!(SftpError::Exists { name: name.clone() });
        }
        fs.rename(&partial, &archive).await
    }
    .await;
    if result.is_err() {
        let _ = fs.remove(&partial).await;
    }
    let _ = fs.rmdir(&temporary).await;
    result
}

fn archive_command(directory: &RemotePath, output: &RemotePath, names: &[String]) -> String {
    format!(
        "cd {} && tar -czf {} {}",
        shell_quote(directory.as_str()),
        shell_quote(output.as_str()),
        names
            .iter()
            .map(|name| shell_quote(&format!("./{name}")))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Delete a path and, for a directory, everything under it: children before
/// their directory. A link is removed as a link.
pub(super) async fn delete_tree<F: RemoteFs>(fs: &F, root: &RemotePath) -> Result<()> {
    let mut stack = vec![(root.clone(), false)];
    while let Some((path, emptied)) = stack.pop() {
        if emptied {
            fs.rmdir(&path).await?;
            continue;
        }
        match fs.metadata(&path).await? {
            None => {}
            Some(metadata) if metadata.kind() == EntryKind::Directory => {
                stack.push((path.clone(), true));
                for child in fs.read_dir(&path).await? {
                    stack.push((path.join(child.name())?, false));
                }
            }
            Some(_) => fs.remove(&path).await?,
        }
    }
    Ok(())
}
