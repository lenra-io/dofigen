use std::collections::HashMap;

use regex::Regex;
use struct_patch::{Merge, Patch};

use crate::{
    AddPatch, Bind, Cache, CacheSharing, Copy, CopyOptions, CopyOptionsPatch, CopyResourcePatch,
    DockerFileCommand, DockerFileLine, Error, HealthcheckPatch, InstructionOption, LintMessage,
    MessageLevel, Network, Port, PortPatch, Result, Run, Security, Stage, TmpFs, User, UserPatch,
    VecDeepPatch, VecDeepPatchCommand, VecPatch, VecPatchCommand,
    parse::{context::ParseContext, split_from},
};

impl ParseContext {
    pub(crate) fn apply(&mut self, line: &DockerFileLine) -> Result<()> {
        if let DockerFileLine::Instruction(instruction) = line {
            log::debug!("Applying instruction: {:?}", instruction);
            match &instruction.command {
                DockerFileCommand::FROM => {
                    self.apply_root()?;
                    self.current_shell = None;

                    if self.current_stage.is_some() {
                        self.add_current_stage_as_builder(
                            self.current_stage_name
                                .clone()
                                .expect("Stage name must be set"),
                        )?;
                    }

                    let (from_name, name) = split_from(&instruction.content);
                    self.current_stage_name = name.map(|n| n.to_string());

                    self.current_stage = Some(Stage {
                        from: self.parse_from(from_name),
                        ..Default::default()
                    });
                }
                DockerFileCommand::ARG => {
                    if let Some(inscruction) = &self.last_inscruction {
                        if !matches!(
                            inscruction.command,
                            DockerFileCommand::FROM | DockerFileCommand::ARG
                        ) {
                            self.messages.push(LintMessage {
                                    level: MessageLevel::Warn,
                                    path: self.get_current_message_path(line),
                                    message: "The ARG instruction is not the first of the stage. It could be used in a previous instruction before the declaration".to_string(),
                                });
                        }
                    } else {
                        return Err(Error::Custom(format!(
                            "Global ARG instruction is not managed yet: {line:?}"
                        )));
                    }
                    let path = self.get_current_message_path(line);
                    let stage = self.current_stage(&instruction)?;
                    let new_messages =
                        add_entries(&mut stage.arg, path, instruction.content.clone())?;
                    self.messages.extend(new_messages);
                }
                DockerFileCommand::LABEL => {
                    let path = self.get_current_message_path(line);
                    let stage = self.current_stage(&instruction)?;
                    let new_messages =
                        add_entries(&mut stage.label, path, instruction.content.clone())?;
                    self.messages.extend(new_messages);
                }
                DockerFileCommand::MAINTAINER => {
                    // Transform to LABEL org.opencontainers.image.authors
                    let path = self.get_current_message_path(line);
                    let stage = self.current_stage(&instruction)?;
                    add_entries(
                        &mut stage.label,
                        path,
                        format!(
                            "{}={}",
                            "org.opencontainers.image.authors", instruction.content,
                        ),
                    )?;
                }
                DockerFileCommand::RUN => {
                    let current_shell = self.current_shell.clone();
                    let context = self.clone();
                    let is_root = self.current_root.is_some();
                    let mut run = if let Some(run) = self.current_root.as_mut() {
                        run
                    } else {
                        &mut self.current_stage(&instruction)?.run
                    };
                    if !run.is_empty() {
                        self.split_current_stage()?;
                        run = if is_root {
                            self.current_root = Some(Run::default());
                            self.current_root.as_mut().unwrap()
                        } else {
                            &mut self.current_stage(&instruction)?.run
                        };
                    }
                    if let Some(shell) = current_shell {
                        run.shell = shell.clone();
                    }
                    if instruction.content.starts_with("<<EOF") {
                        let mut lines = instruction
                            .content
                            .lines()
                            .map(str::to_string)
                            .collect::<Vec<_>>();
                        lines.remove(0);
                        lines.remove(lines.len() - 1);
                        run.run.append(&mut lines);
                    } else {
                        let mut commands = instruction
                            .content
                            .split("&&")
                            .map(str::trim)
                            .map(str::to_string)
                            .collect::<Vec<_>>();
                        run.run.append(&mut commands);
                    }
                    let messages = run.apply_options(&context, instruction.options.clone())?;
                    self.messages.extend(messages);
                }
                DockerFileCommand::COPY => {
                    // TODO: manege heredocs
                    let copy = instruction.content.parse::<CopyResourcePatch>()?;
                    let mut copy: Copy = if let CopyResourcePatch::Copy(copy) = copy {
                        copy.into()
                    } else {
                        return Err(Error::Custom(
                            "COPY instruction content must be a CopyResourcePatch".to_string(),
                        ));
                    };
                    let target = copy.options.target.ok_or(Error::Custom(
                        "COPY instruction must have at least one source and a target".to_string(),
                    ))?;
                    let (options, exclude, not_managed_options) =
                        parse_copy_options(&instruction.options)?;

                    let mut options: CopyOptions = options.into();

                    options.target = Some(target);
                    copy.exclude = exclude;

                    for option in not_managed_options.iter() {
                        match option {
                            crate::InstructionOption::Flag(name) => match name.as_str() {
                                "parents" => copy.parents = Some(true),
                                _ => unreachable!("Unknown COPY flag option: {name}"),
                            },
                            crate::InstructionOption::WithValue(name, value) => match name.as_str()
                            {
                                "parents" => copy.parents = Some(true),
                                "from" => copy.from = self.parse_from(value.as_str()),
                                _ => unreachable!("Unknown COPY option: {name}"),
                            },
                            crate::InstructionOption::WithOptions(
                                name,
                                instruction_option_options,
                            ) => {
                                todo!(
                                    "Unknown COPY option {name} with sub options: {instruction_option_options:?}"
                                )
                            }
                        }
                    }
                    copy.options = options;
                    self.add_copy(&instruction, crate::CopyResource::Copy(copy))?;
                }
                DockerFileCommand::ADD => {
                    let (options, exclude, not_managed_options) =
                        parse_copy_options(&instruction.options)?;
                    let add_options = CopyResourcePatch::Unknown(crate::UnknownPatch {
                        options: Some(options),
                        exclude: Some(exclude.into_patch()),
                    });

                    let copy_resource = instruction.content.parse::<CopyResourcePatch>()?;
                    let copy_resource = if let CopyResourcePatch::AddGitRepo(add_git) =
                        &copy_resource
                    {
                        let mut add_git = add_git.clone();
                        println!("add_git: {add_git:?}");
                        for option in not_managed_options.iter() {
                            match option {
                                crate::InstructionOption::Flag(name) => match name.as_str() {
                                    _ => unreachable!("Unknown ADD flag option: {name}"),
                                },
                                crate::InstructionOption::WithValue(name, value) => {
                                    match name.as_str() {
                                        "keep-git-dir" => {
                                            add_git.keep_git_dir =
                                                Some(Some(value.parse().map_err(Error::from)?));
                                        }
                                        _ => unreachable!("Unknown ADD option: {name}"),
                                    }
                                }
                                crate::InstructionOption::WithOptions(
                                    name,
                                    instruction_option_options,
                                ) => todo!(
                                    "Unknown ADD option {name} with sub options: {instruction_option_options:?}"
                                ),
                            }
                        }
                        copy_resource
                    } else {
                        let mut add = instruction.content.parse::<AddPatch>()?;

                        for option in not_managed_options.iter() {
                            match option {
                                crate::InstructionOption::Flag(name) => match name.as_str() {
                                    _ => unreachable!("Unknown ADD flag option: {name}"),
                                },
                                crate::InstructionOption::WithValue(name, value) => {
                                    match name.as_str() {
                                        "checksum" => {
                                            add.checksum = Some(Some(value.clone()));
                                        }
                                        _ => unreachable!("Unknown ADD option: {name}"),
                                    }
                                }
                                crate::InstructionOption::WithOptions(
                                    name,
                                    instruction_option_options,
                                ) => todo!(
                                    "Unknown ADD option {name} with sub options: {instruction_option_options:?}"
                                ),
                            }
                        }
                        CopyResourcePatch::Add(add)
                    };

                    let copy_resource = copy_resource.merge(add_options);
                    self.add_copy(&instruction, copy_resource.into())?;
                }
                DockerFileCommand::WORKDIR => {
                    let has_root_run = self
                        .current_root
                        .as_ref()
                        .is_some_and(|root| !root.is_empty());
                    let has_root_user = self.current_root.is_some();
                    let stage = self.current_stage(&instruction)?;
                    // The generator always writes WORKDIR before the COPY and RUN
                    // instructions of a stage. Split the stage when a WORKDIR would
                    // otherwise move before some of them, or when the stage already
                    // has a workdir since a stage only supports one.
                    let must_split = stage.workdir.is_some()
                        || !stage.copy.is_empty()
                        || !stage.run.is_empty()
                        || stage.root.as_ref().is_some_and(|root| !root.is_empty())
                        || has_root_run;
                    if must_split {
                        self.split_current_stage()?;
                        if has_root_user {
                            // Splitting applies the pending root run to the previous
                            // stage, keep the root user for the next instructions.
                            self.current_root = Some(Run::default());
                        }
                    }
                    let stage = self.current_stage(&instruction)?;
                    stage.workdir = Some(instruction.content.clone());
                }
                DockerFileCommand::ENV => {
                    let path = self.get_current_message_path(line);
                    let stage = self.current_stage(&instruction)?;
                    let new_messages =
                        add_entries(&mut stage.env, path, instruction.content.clone())?;
                    self.messages.extend(new_messages);
                }
                DockerFileCommand::EXPOSE => {
                    let dofigen_patch = self.current_dofigen_patch(instruction)?;
                    let ports = instruction
                        .content
                        .clone()
                        .split_whitespace()
                        .map(|port_str| {
                            port_str
                                .parse()
                                .map_err(Error::from)
                                .map(|port_patch: PortPatch| {
                                    let mut port = Port::default();
                                    port.apply(port_patch);
                                    port
                                })
                        })
                        .collect::<Result<Vec<Port>>>()?;
                    let expose = if let Some(expose) = dofigen_patch.expose.as_mut() {
                        expose
                    } else {
                        dofigen_patch.expose = Some(VecDeepPatch::default());
                        &mut dofigen_patch.expose.as_mut().unwrap()
                    };
                    expose.commands.push(VecDeepPatchCommand::Append(ports));
                }
                DockerFileCommand::USER => {
                    let stage = self.current_stage.as_ref();
                    let has_user = stage.and_then(|s| s.user.as_ref()).is_some();
                    let has_run = stage.map(|s| !s.run.is_empty()).unwrap_or(false);
                    let user = if let Some((user, group)) = instruction.content.split_once(":") {
                        User {
                            user: user.to_string(),
                            group: Some(group.to_string()),
                        }
                    } else {
                        User {
                            user: instruction.content.clone(),
                            group: None,
                        }
                    };
                    if has_user || has_run {
                        self.split_current_stage()?;
                    }
                    if user.user == "0" || user.user.to_lowercase() == "root" {
                        if self.current_root.is_some() {
                            todo!("Many ROOT USER instructions are not managed yet");
                        }
                        self.current_root = Some(Run::default());
                    } else {
                        let stage = self.current_stage(&instruction)?;
                        stage.user = Some(user);
                        self.apply_root()?;
                    }
                }
                DockerFileCommand::VOLUME => {
                    let dofigen_patch = self.current_dofigen_patch(instruction)?;
                    let volumes = parse_json_array(&instruction.content)?;
                    let volume = if let Some(volume) = dofigen_patch.volume.as_mut() {
                        volume
                    } else {
                        dofigen_patch.volume = Some(VecPatch::default());
                        &mut dofigen_patch.volume.as_mut().unwrap()
                    };
                    volume.commands.push(VecPatchCommand::Append(volumes));
                }
                DockerFileCommand::SHELL => {
                    self.current_shell = Some(parse_json_array(&instruction.content)?);
                }
                DockerFileCommand::HEALTHCHECK => {
                    let path = self.get_current_message_path(line);
                    let mut healthcheck = HealthcheckPatch {
                        cmd: Some(parse_json_array(&instruction.content)?.join(" ")),
                        interval: Some(None),
                        retries: Some(None),
                        start: Some(None),
                        timeout: Some(None),
                    };
                    instruction.options.iter().for_each(|option| {
                            match option {
                                crate::InstructionOption::WithValue(name, value) => {
                                    match name.as_str() {
                                        "interval" => {
                                            healthcheck.interval = Some(Some(value.clone()));
                                            return;
                                        }
                                        "retries" => {
                                            if let Ok(parsed) = value.parse() {
                                                healthcheck.retries = Some(Some(parsed));
                                            } else {
                                                self.messages.push(LintMessage {
                                    level: MessageLevel::Error,
                                    message: format!("Could not parse healthcheck {} option for value: '{}'", name, value),
                                    path: path.clone(),
                                });
                                            }
                                            return;
                                        }
                                        "start-period" => {
                                            healthcheck.start = Some(Some(value.clone()));
                                            return;
                                        }
                                        "timeout" => {
                                            healthcheck.timeout = Some(Some(value.clone()));
                                            return;
                                        }
                                        _ => {}
                                    }
                                }
                                _ => {}
                            }
                            self.messages.push(LintMessage {
                                level: MessageLevel::Warn,
                                message: format!(
                                    "HEALTHCHECK option '{option:?}' is not managed yet"
                                ),
                                path: self.get_current_message_path(line),
                            });
                        });
                    let dofigen_patch = self.current_dofigen_patch(instruction)?;
                    dofigen_patch.healthcheck = Some(Some(healthcheck));
                }
                DockerFileCommand::CMD => {
                    let dofigen_patch = self.current_dofigen_patch(instruction)?;
                    dofigen_patch.cmd = Some(VecPatch {
                        commands: vec![VecPatchCommand::ReplaceAll(parse_json_array(
                            &instruction.content,
                        )?)],
                    });
                }
                DockerFileCommand::ENTRYPOINT => {
                    let dofigen_patch = self.current_dofigen_patch(instruction)?;
                    dofigen_patch.entrypoint = Some(VecPatch {
                        commands: vec![VecPatchCommand::ReplaceAll(parse_json_array(
                            &instruction.content,
                        )?)],
                    });
                }
                DockerFileCommand::Unknown(command) => {
                    todo!("Unknown instruction {:?} is not managed yet", command)
                }
            }
            self.last_inscruction = Some(instruction.clone());
        }
        Ok(())
    }
}

impl Run {
    fn apply_options(
        &mut self,
        context: &ParseContext,
        options: Vec<InstructionOption>,
    ) -> Result<Vec<LintMessage>> {
        let mut messages = vec![];
        options.iter().map(|option| {
            match option {
                InstructionOption::Flag(name) => match name.as_str() {
                    _ => return Err(Error::Custom(format!(
                        "Unknown RUN flag option: {name}"
                    ))),
                },
                InstructionOption::WithValue(name, value) => match name.as_str() {
                    "network" => {
                        self.network = Some(match value.as_str() {
                            "default" => Network::Default,
                            "none" => Network::None,
                            "host" => Network::Host,
                                other => {return Err(Error::Custom(format!(
                        "Unknown RUN network option value: {other}"
                            )))
                        }});
                    },
                        "security" => {
                            self.security = Some(match value.as_str() {
                            "insecure" => Security::Insecure,
                            "sandbox" => Security::Sandbox,
                                other => {return Err(Error::Custom(format!(
                        "Unknown RUN security option value: {other}"
                            )))
                        }});
                        },
                    _ => return Err(Error::Custom(format!(
                        "Unknown RUN option: {name}"
                    ))),
                },
                InstructionOption::WithOptions(
                    name,
                    options,
                ) => match name.as_str() {
                    "mount" => {
                        let mount_type = options.iter()
                        .find(|opt|opt.name=="type")
                        .map(|opt|opt.value.clone())
                        .flatten()
                        .ok_or(Error::Custom(format!(
                            "Mount type is not specified in the RUN option: {option:?}"
                        )))?;
                        match mount_type.as_str() {
                            "bind" => {
                                let mut bind = Bind::default();
                                for opt in options.iter() {
                                    match opt.name.as_str() {
                                        "type" => {}
                                        "source" => bind.source = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "target" | "dst" | "destination" => bind.target = opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?,
                                        "from" => bind.from = context.parse_from(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?.as_str()),
                                        "rw" | "readwrite" => bind.readwrite = Some(opt.value.clone()
                                            .map(|str|str.parse())
                                            .unwrap_or(Ok(true))?),
                                        _ => return Err(Error::Custom(format!(
                                            "Unknown RUN mount option: {}", opt.name
                                        ))),
                                    }
                                }
                                if bind.target.is_empty() {
                                    messages.push(
                                        LintMessage {
                                            level: MessageLevel::Warn,
                                            path: vec!["RUN".to_string(), format!("mount={mount_type}")], 
                                            message: "Target is not specified for the bind mount in the RUN option".to_string()
                                        }
                                    );
                                }
                                self.bind.push(bind);
                            }
                            "cache" => {
                                let mut cache = Cache::default();
                                for opt in options.iter() {
                                    match opt.name.as_str() {
                                        "type" => {}
                                        "id" => cache.id = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "target" | "dst" | "destination" => cache.target = opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?,
                                        "ro" | "readonly" => cache.readonly = Some(opt.value.clone()
                                            .map(|str|str.parse())
                                            .unwrap_or(Ok(true))?),
                                        "sharing" => cache.sharing = Some(match &opt.value {
                                            Some(str) => match str.as_str() {
                                                "shared" => CacheSharing::Shared,
                                                "private" => CacheSharing::Private,
                                                "locked" => CacheSharing::Locked,
                                                other => return Err(Error::Custom(format!(
                                                    "Unknown cache sharing option value: {other}"
                                                ))),
                                            },
                                            None => return Err(none_mount_option_value_error( &mount_type, &opt.name)),
                                        }),
                                        "from" => cache.from = context.parse_from(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?.as_str()),
                                        "source" => cache.source = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "mode" => cache.chmod = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "uid" => {
                                            if cache.chown.is_none() {
                                                cache.chown = Some(User::default());
                                            }
                                            cache.chown.as_mut().unwrap().user = opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?;
                                        },
                                        "gid" => {
                                            if cache.chown.is_none() {
                                                cache.chown = Some(User::default());
                                            }
                                            cache.chown.as_mut().unwrap().group = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?);
                                        },
                                        _ => return Err(Error::Custom(format!(
                                            "Unknown RUN cache mount option: {}", opt.name
                                        ))),
                                    }
                                }
                                if cache.target.is_empty() {
                                    messages.push(
                                        LintMessage {
                                            level: MessageLevel::Warn,
                                            path: vec!["RUN".to_string(), format!("mount={mount_type}")],
                                            message: "Target is not specified for the cache mount in the RUN option".to_string()
                                        }
                                    );
                                }
                                self.cache.push(cache);
                            }
                            "tmpfs" => {
                                let mut tmpfs = TmpFs::default();
                                for opt in options.iter() {
                                    match opt.name.as_str() {
                                        "type" => {}
                                        "target" | "dst" | "destination" => tmpfs.target = opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?,
                                        "size" => tmpfs.size = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        _ => return Err(Error::Custom(format!(
                                            "Unknown RUN tmpfs mount option: {}", opt.name
                                        ))),
                                    }
                                }
                                if tmpfs.target.is_empty() {
                                    messages.push(
                                        LintMessage {
                                            level: MessageLevel::Warn,
                                            path: vec!["RUN".to_string(), format!("mount={mount_type}")],
                                            message: "Target is not specified for the tmpfs mount in the RUN option".to_string()
                                        }
                                    );
                                }
                                self.tmpfs.push(tmpfs);
                            }
                            "secret" => {
                                let mut secret = crate::Secret::default();
                                for opt in options.iter() {
                                    match opt.name.as_str() {
                                        "type" => {}
                                        "id" => secret.id = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "target" | "dst" | "destination" => secret.target = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "env" => secret.env = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "required" => secret.required = Some(opt.value.clone()
                                            .map(|str|str.parse())
                                            .unwrap_or(Ok(true))?),
                                        "mode" => secret.mode = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "uid" => 
                                            secret.uid = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?.parse().map_err(Error::from)?),
                                        "gid" =>
                                            secret.gid = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?.parse().map_err(Error::from)?),
                                        _ => return Err(Error::Custom(format!(
                                            "Unknown RUN secret mount option: {}", opt.name
                                        ))),
                                    }
                                }
                                if secret.target.is_none() && secret.env.is_none() && secret.id.is_none() {
                                    messages.push(
                                        LintMessage {
                                            level: MessageLevel::Warn,
                                            path: vec!["RUN".to_string(),
                                            format!("mount={mount_type}")], message: "At least one of id, env or target must be specified for the secret mount in the RUN option".to_string()
                                        }
                                    );
                                }
                                self.secret.push(secret);
                            }
                            "ssh" => {
                                let mut ssh = crate::Ssh::default();
                                for opt in options.iter() {
                                    match opt.name.as_str() {
                                        "type" => {}
                                        "id" => ssh.id = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "target" | "dst" | "destination" => ssh.target = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "required" => ssh.required = Some(opt.value.clone()
                                            .map(|str|str.parse())
                                            .unwrap_or(Ok(true))?),
                                        "mode" => ssh.mode = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?),
                                        "uid" => 
                                            ssh.uid = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?.parse().map_err(Error::from)?),
                                        "gid" =>
                                            ssh.gid = Some(opt.value.clone().ok_or(none_mount_option_value_error( &mount_type, &opt.name))?.parse().map_err(Error::from)?),
                                        _ => return Err(Error::Custom(format!(
                                            "Unknown RUN ssh mount option: {}", opt.name
                                        ))),
                                    }
                                }
                                if ssh.target.is_none() && ssh.id.is_none() {
                                    messages.push(
                                        LintMessage {
                                            level: MessageLevel::Warn,
                                            path: vec!["RUN".to_string(), format!("mount={mount_type}")],
                                            message: "At least one of id or target must be specified for the ssh mount in the RUN option".to_string()
                                        }
                                    );
                                }
                                self.ssh.push(ssh);
                            }
                            other => return Err(Error::Custom(format!(
                                "Unknown RUN mount type: {other}"
                            ))),
                        }
                    },
                    _ => return Err(Error::Custom(format!(
                    "Unknown RUN option {name} with sub options: {options:?}"
                ))),
                },
            }

                        Ok(())
            }).collect::<Result<Vec<_>>>()?;
        Ok(messages)
    }
}

fn none_mount_option_value_error(mount_type: &String, option_name: &String) -> Error {
    Error::Custom(format!(
        "{option_name} is not specified for the {mount_type} mount in the RUN option"
    ))
}

fn parse_copy_options(
    options: &[crate::InstructionOption],
) -> Result<(CopyOptionsPatch, Vec<String>, Vec<crate::InstructionOption>)> {
    let mut copy_options = CopyOptionsPatch::default();
    let mut exclude = vec![];
    let mut not_managed_options = vec![];
    for option in options {
        match option {
            crate::InstructionOption::Flag(name) => match name.as_str() {
                "link" => copy_options.link = Some(Some(true)),
                _ => not_managed_options.push(option.clone()),
            },
            crate::InstructionOption::WithValue(name, value) => match name.as_str() {
                "link" => copy_options.link = Some(Some(value.parse().map_err(Error::from)?)),
                "chown" => copy_options.chown = Some(Some(value.parse::<UserPatch>()?.into())),
                "chmod" => copy_options.chmod = Some(Some(value.clone())),
                "exclude" => exclude.push(value.clone()),
                _ => not_managed_options.push(option.clone()),
            },
            crate::InstructionOption::WithOptions(_, _) => not_managed_options.push(option.clone()),
        }
    }
    Ok((copy_options, exclude, not_managed_options))
}

fn add_entries(
    entries: &mut HashMap<String, String>,
    path: Vec<String>,
    content: String,
) -> Result<Vec<LintMessage>> {
    let mut messages: Vec<LintMessage> = vec![];
    let (new_entries, parse_messages) = parse_key_value_entries(content)?;
    messages.extend(parse_messages.into_iter().map(|m| {
        let mut path = path.clone();
        path.extend(m.path);
        LintMessage { path, ..m }
    }));
    for (k, v) in new_entries {
        if entries.contains_key(&k) {
            let mut path = path.clone();
            path.push(k.clone());
            messages.push(LintMessage {
                message: format!("Duplicate key '{k}' found. The last one will be used."),
                level: MessageLevel::Warn,
                path,
            });
        }
        entries.insert(k, v);
    }
    Ok(messages)
}

fn parse_key_value_entries(content: String) -> Result<(HashMap<String, String>, Vec<LintMessage>)> {
    let mut entries = HashMap::new();
    let mut messages = Vec::new();
    let clean_content = content.replace("\\\n", "\n");
    let regex =
        Regex::new("(?<key>(?:[^=\\s\"]+|\"[^=\"]+\"))(?:=(?<value>(?:[^=\\s\"]+|\"[^=\"]+\")))?")?;
    for m in regex.find_iter(clean_content.as_str()) {
        let m = m.as_str();
        let captures = regex.captures(m).unwrap();
        let mut key = captures.name("key").unwrap().as_str().to_string();
        if key.starts_with('"') && key.ends_with('"') {
            key = key[1..key.len() - 1].to_string();
        }
        let mut value = captures
            .name("value")
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if value.starts_with('"') && value.ends_with('"') {
            value = value[1..value.len() - 1].to_string();
        }

        if entries.contains_key(&key) {
            messages.push(LintMessage {
                message: format!("Duplicate key '{key}' found. The last one will be used."),
                path: vec![key.clone()],
                level: MessageLevel::Warn,
            });
        }

        entries.insert(key, value);
    }
    Ok((entries, messages))
}

fn parse_json_array(content: &str) -> Result<Vec<String>> {
    return if content.starts_with('[') && content.ends_with(']') {
        serde_json::from_str(content).map_err(Error::from)
    } else {
        Ok(vec![content.to_string()])
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dockerfile_struct::*;
    use crate::dofigen_struct::*;
    use pretty_assertions_sorted::assert_eq_sorted;

    mod dockerignore {

        use super::*;

        #[test]
        fn simple() {
            let dockerignore = DockerIgnore {
                lines: vec![
                    DockerIgnoreLine::Pattern("*.tmp".to_string()),
                    DockerIgnoreLine::Pattern("/test/".to_string()),
                ],
            };

            let result = Dofigen::from_dockerfile(
                DockerFile {
                    lines: vec![DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    })],
                },
                Some(dockerignore),
            );

            let dofigen = result.unwrap();

            assert_eq!(dofigen.ignore.len(), 2);
            assert_eq_sorted!(dofigen.ignore, vec!["*.tmp", "/test/"]);
        }

        #[test]
        fn with_negate_patterns() {
            let dockerignore = DockerIgnore {
                lines: vec![
                    DockerIgnoreLine::Pattern("*.tmp".to_string()),
                    DockerIgnoreLine::NegatePattern("test.tmp".to_string()),
                    DockerIgnoreLine::Pattern("/test/".to_string()),
                    DockerIgnoreLine::NegatePattern("/test/lib.ts".to_string()),
                ],
            };

            let result = Dofigen::from_dockerfile(
                DockerFile {
                    lines: vec![DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    })],
                },
                Some(dockerignore),
            );

            let dofigen = result.unwrap();

            assert_eq!(dofigen.ignore.len(), 4);
            assert_eq_sorted!(
                dofigen.ignore,
                vec!["*.tmp", "!test.tmp", "/test/", "!/test/lib.ts"]
            );
        }
    }

    mod from {

        use super::*;

        #[test]
        fn image_ubuntu() {
            let dockerfile = DockerFile {
                lines: vec![DockerFileLine::Instruction(DockerFileInsctruction {
                    command: DockerFileCommand::FROM,
                    content: "ubuntu:25.04".to_string(),
                    options: vec![],
                })],
            };

            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.from,
                FromContext::FromImage(ImageName {
                    path: "ubuntu".to_string(),
                    version: Some(ImageVersion::Tag("25.04".to_string())),
                    ..Default::default()
                })
            );
        }

        #[test]
        fn build_stage_and_main_stage_from_scratch() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as builder".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "scratch AS runtime".to_string(),
                        options: vec![],
                    }),
                ],
            };

            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 1);
            assert!(dofigen.builders.contains_key("builder"));
            assert_eq_sorted!(
                dofigen.builders["builder"].from,
                FromContext::FromImage(ImageName {
                    path: "ubuntu".to_string(),
                    version: Some(ImageVersion::Tag("25.04".to_string())),
                    ..Default::default()
                })
            );
            assert_eq_sorted!(dofigen.stage.from, FromContext::FromContext(None));
        }

        #[test]
        fn from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as test".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "test".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.builders,
                HashMap::from([(
                    "test".to_string(),
                    Stage {
                        from: FromContext::FromImage(ImageName {
                            path: "ubuntu".to_string(),
                            version: Some(ImageVersion::Tag("25.04".to_string())),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    }
                )])
            );

            assert_eq_sorted!(
                dofigen.stage.from,
                FromContext::FromBuilder("test".to_string())
            );
        }

        #[test]
        fn without_from() {
            let dockerfile = DockerFile { lines: vec![] };

            let dockerignore = None;

            let result = Dofigen::from_dockerfile(dockerfile, dockerignore);

            assert!(result.is_err());
            let error = result.unwrap_err();

            assert_eq_sorted!(error.to_string(), "No FROM instruction found in Dockerfile");
        }
    }

    mod arg {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ARG,
                        content: "FOO=bar".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.arg,
                HashMap::from([("FOO".to_string(), "bar".to_string())])
            );
        }

        #[test]
        fn multiline() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ARG,
                        content: "FOO=bar baz \\\n\t test=OK".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.arg,
                HashMap::from([
                    ("FOO".to_string(), "bar".to_string()),
                    ("baz".to_string(), String::new()),
                    ("test".to_string(), "OK".to_string())
                ])
            );
        }

        #[test]
        fn with_space() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ARG,
                        content: "FOO=\"bar baz\"".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.arg,
                HashMap::from([("FOO".to_string(), "bar baz".to_string())])
            );
        }
    }

    mod label {
        use super::*;

        #[test]

        fn all_formats() {
            // See: https://docs.docker.com/reference/dockerfile/#label
            // LABEL "com.example.vendor"="ACME Incorporated"
            // LABEL com.example.label-with-value="foo"
            // LABEL version="1.0"
            // LABEL description="This text illustrates \
            // that label-values can span multiple lines."

            let dockerfile = DockerFile {
						lines: vec![
							DockerFileLine::Instruction(DockerFileInsctruction {
								command: DockerFileCommand::FROM,
								content: "ubuntu:25.04".to_string(),
								options: vec![],
							}),
							DockerFileLine::Instruction(DockerFileInsctruction {
								command: DockerFileCommand::LABEL,
								content: "\"com.example.vendor\"=\"ACME Incorporated\"".to_string(),
								options: vec![],
							}),
							DockerFileLine::Instruction(DockerFileInsctruction {
								command: DockerFileCommand::LABEL,
								content: "com.example.label-with-value=\"foo\"".to_string(),
								options: vec![],
							}),
							DockerFileLine::Instruction(DockerFileInsctruction {
								command: DockerFileCommand::LABEL,
								content: "version=\"1.0\"".to_string(),
								options: vec![],
							}),
							DockerFileLine::Instruction(DockerFileInsctruction {
								command: DockerFileCommand::LABEL,
								content: "description=\"This text illustrates \\\nthat label-values can span multiple lines.\"".to_string(),
								options: vec![],
							}),
						],
					};

            let result = Dofigen::from_dockerfile(dockerfile, None);

            let dofigen = result.unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.label,
                HashMap::from([
                    (
                        "com.example.vendor".to_string(),
                        "ACME Incorporated".to_string()
                    ),
                    (
                        "com.example.label-with-value".to_string(),
                        "foo".to_string()
                    ),
                    ("version".to_string(), "1.0".to_string()),
                    (
                        "description".to_string(),
                        "This text illustrates \nthat label-values can span multiple lines."
                            .to_string()
                    )
                ])
            );
        }

        #[test]
        fn from_maintainer() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::MAINTAINER,
                        content: "taorepoara".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let result = Dofigen::from_dockerfile(dockerfile, None);
            let dofigen = result.unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.label,
                HashMap::from([(
                    "org.opencontainers.image.authors".to_string(),
                    "taorepoara".to_string()
                )])
            );
        }
    }

    mod copy {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file.txt /app/".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.copy,
                vec![CopyResource::Copy(Copy {
                    paths: vec!["file.txt".to_string()],
                    options: CopyOptions {
                        target: Some("/app/".to_string()),
                        ..Default::default()
                    },
                    ..Default::default()
                })]
            );
        }

        #[test]
        fn many() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file1.txt /app/".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file2.txt /app/".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.copy,
                vec![
                    CopyResource::Copy(Copy {
                        paths: vec!["file1.txt".to_string()],
                        options: CopyOptions {
                            target: Some("/app/".to_string()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    CopyResource::Copy(Copy {
                        paths: vec!["file2.txt".to_string()],
                        options: CopyOptions {
                            target: Some("/app/".to_string()),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                ]
            );
        }

        #[test]
        fn copy_and_add() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file1.txt /app/".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ADD,
                        content: "file2.txt /app/".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 0);
            assert_eq_sorted!(
                dofigen.stage.copy,
                vec![
                    CopyResource::Copy(Copy {
                        paths: vec!["file1.txt".to_string()],
                        options: CopyOptions {
                            target: Some("/app/".to_string()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    CopyResource::Add(Add {
                        files: vec![Resource::File("file2.txt".into()),],
                        options: CopyOptions {
                            target: Some("/app/".to_string()),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                ]
            );
        }

        #[test]
        fn with_chown_chmod_link_flag() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file.txt /app/".to_string(),
                        options: vec![
                            crate::InstructionOption::Flag("link".to_string()),
                            crate::InstructionOption::WithValue(
                                "chown".to_string(),
                                "user:group".to_string(),
                            ),
                            crate::InstructionOption::WithValue(
                                "chmod".to_string(),
                                "0755".to_string(),
                            ),
                        ],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq_sorted!(
                dofigen.stage.copy,
                vec![CopyResource::Copy(Copy {
                    paths: vec!["file.txt".to_string()],
                    options: CopyOptions {
                        target: Some("/app/".to_string()),
                        chown: Some(User {
                            user: "user".to_string(),
                            group: Some("group".to_string())
                        }),
                        chmod: Some("0755".to_string()),
                        link: Some(true),
                        ..Default::default()
                    },
                    ..Default::default()
                })]
            );
        }

        #[test]
        fn with_exclude_parents_and_from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as builder".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file.txt /app/".to_string(),
                        options: vec![
                            crate::InstructionOption::WithValue(
                                "exclude".to_string(),
                                "*.log".to_string(),
                            ),
                            crate::InstructionOption::WithValue(
                                "from".to_string(),
                                "builder".to_string(),
                            ),
                            crate::InstructionOption::Flag("parents".to_string()),
                        ],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq_sorted!(
                dofigen.stage.copy,
                vec![CopyResource::Copy(Copy {
                    paths: vec!["file.txt".to_string()],
                    options: CopyOptions {
                        target: Some("/app/".to_string()),
                        ..Default::default()
                    },
                    exclude: vec!["*.log".to_string()],
                    parents: Some(true),
                    from: FromContext::FromBuilder("builder".to_string()),
                    ..Default::default()
                })]
            );
        }

        #[test]
        fn add_with_checksum_option() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ADD,
                        content: "file2.txt /app/".to_string(),
                        options: vec![crate::InstructionOption::WithValue(
                            "checksum".to_string(),
                            "sha256:abcd".to_string(),
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq_sorted!(
                dofigen.stage.copy,
                vec![CopyResource::Add(Add {
                    files: vec![Resource::File("file2.txt".into())],
                    options: CopyOptions {
                        target: Some("/app/".to_string()),
                        ..Default::default()
                    },
                    checksum: Some("sha256:abcd".to_string()),
                    ..Default::default()
                })]
            );
        }
    }

    mod run {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello World".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello World".to_string()],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn run_heredoc() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "<<EOF\nline1\nline2\nEOF".to_string(),
                        options: vec![],
                    }),
                ],
            };

            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["line1".to_string(), "line2".to_string()],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn run_split_with_and_and() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo one &&   echo two".to_string(),
                        options: vec![],
                    }),
                ],
            };

            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo one".to_string(), "echo two".to_string()],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn before_copy() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Coucou".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::COPY,
                        content: "file.txt /app/".to_string(),
                        options: vec![],
                    }),
                ],
            };

            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 1);
            assert_eq_sorted!(
                dofigen,
                Dofigen {
                    builders: HashMap::from([(
                        "runtime-builder-1".to_string(),
                        Stage {
                            from: FromContext::FromImage(ImageName {
                                path: "ubuntu".to_string(),
                                version: Some(ImageVersion::Tag("25.04".to_string(),),),
                                ..Default::default()
                            }),
                            run: Run {
                                run: vec!["echo Coucou".to_string()],
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    )]),
                    stage: Stage {
                        from: FromContext::FromBuilder("runtime-builder-1".to_string()),
                        copy: vec![CopyResource::Copy(Copy {
                            paths: vec!["file.txt".to_string()],
                            options: CopyOptions {
                                target: Some("/app/".to_string()),
                                ..Default::default()
                            },
                            ..Default::default()
                        }),],
                        ..Default::default()
                    },
                    ..Default::default()
                }
            );
        }

        #[test]
        fn before_root() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo before root".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::USER,
                        content: "0".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo after root".to_string(),
                        options: vec![],
                    }),
                ],
            };

            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 1);
            assert_eq_sorted!(
                dofigen,
                Dofigen {
                    builders: HashMap::from([(
                        "runtime-builder-1".to_string(),
                        Stage {
                            from: FromContext::FromImage(ImageName {
                                path: "ubuntu".to_string(),
                                version: Some(ImageVersion::Tag("25.04".to_string(),),),
                                ..Default::default()
                            }),
                            run: Run {
                                run: vec!["echo before root".to_string()],
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    )]),
                    stage: Stage {
                        from: FromContext::FromBuilder("runtime-builder-1".to_string()),
                        root: Some(Run {
                            run: vec!["echo after root".to_string()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            );
        }

        #[test]
        fn before_user() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo before user".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::USER,
                        content: "1000".to_string(),
                        options: vec![],
                    }),
                ],
            };

            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();

            assert_eq!(dofigen.ignore.len(), 0);
            assert_eq!(dofigen.builders.len(), 1);
            assert_eq_sorted!(
                dofigen,
                Dofigen {
                    builders: HashMap::from([(
                        "runtime-builder-1".to_string(),
                        Stage {
                            from: FromContext::FromImage(ImageName {
                                path: "ubuntu".to_string(),
                                version: Some(ImageVersion::Tag("25.04".to_string(),),),
                                ..Default::default()
                            }),
                            run: Run {
                                run: vec!["echo before user".to_string()],
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    )]),
                    stage: Stage {
                        from: FromContext::FromBuilder("runtime-builder-1".to_string()),
                        user: Some(User {
                            user: "1000".to_string(),
                            group: None
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            );
        }

        #[test]
        fn bind_file() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "cat dofigen.yml".to_string(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".to_string(),
                            vec![
                                InstructionOptionOption {
                                    name: "type".to_string(),
                                    value: Some("bind".to_string()),
                                },
                                InstructionOptionOption {
                                    name: "source".to_string(),
                                    value: Some("dofigen.yml".to_string()),
                                },
                                InstructionOptionOption {
                                    name: "target".to_string(),
                                    value: Some("dofigen.yml".to_string()),
                                },
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["cat dofigen.yml".to_string()],
                    bind: vec![Bind {
                        source: Some("dofigen.yml".to_string()),
                        target: "dofigen.yml".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn cache_dir() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "mkdir -p target && echo coucou >> target/log.txt".to_string(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".to_string(),
                            vec![
                                InstructionOptionOption {
                                    name: "type".to_string(),
                                    value: Some("cache".to_string()),
                                },
                                InstructionOptionOption {
                                    name: "target".to_string(),
                                    value: Some("target".to_string()),
                                },
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec![
                        "mkdir -p target".to_string(),
                        "echo coucou >> target/log.txt".to_string()
                    ],
                    cache: vec![Cache {
                        target: "target".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_script_and_caches_with_named_user() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![
                                InstructionOptionOption::new("type", "cache".into()),
                                InstructionOptionOption::new("target", "/path/to/cache".into()),
                                InstructionOptionOption::new_flag("readonly"),
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    cache: vec![Cache {
                        target: "/path/to/cache".into(),
                        readonly: Some(true),
                        ..Default::default()
                    }]
                    .into(),
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_script_and_caches_with_uid_user() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![
                                InstructionOptionOption::new("type", "cache".into()),
                                InstructionOptionOption::new("target", "/path/to/cache".into()),
                                InstructionOptionOption::new("uid", "1000".into()),
                                InstructionOptionOption::new("gid", "1000".into()),
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    cache: vec![Cache {
                        target: "/path/to/cache".into(),
                        chown: Some(User {
                            user: "1000".into(),
                            group: Some("1000".into())
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_script_and_caches_with_uid_user_without_group() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![
                                InstructionOptionOption::new("type", "cache".into()),
                                InstructionOptionOption::new("target", "/path/to/cache".into()),
                                InstructionOptionOption::new("uid", "1000".into()),
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    cache: vec![Cache {
                        target: "/path/to/cache".into(),
                        chown: Some(User {
                            user: "1000".into(),
                            group: None
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_tmpfs() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![
                                InstructionOptionOption::new("type", "tmpfs".into()),
                                InstructionOptionOption::new("target", "/path/to/tmpfs".into()),
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    tmpfs: vec![TmpFs {
                        target: "/path/to/tmpfs".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_secret() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![
                                InstructionOptionOption::new("type", "secret".into()),
                                InstructionOptionOption::new("id", "test".into()),
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    secret: vec![Secret {
                        id: Some("test".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_secret_empty() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![InstructionOptionOption::new("type", "secret".into())],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    secret: vec![Secret::default()],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_ssh() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![
                                InstructionOptionOption::new("type", "ssh".into()),
                                InstructionOptionOption::new("id", "test".into()),
                            ],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    ssh: vec![Ssh {
                        id: Some("test".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            );
        }

        #[test]
        fn with_ssh_empty() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo Hello".into(),
                        options: vec![InstructionOption::WithOptions(
                            "mount".into(),
                            vec![InstructionOptionOption::new("type", "ssh".into())],
                        )],
                    }),
                ],
            };
            let dofigen = Dofigen::from_dockerfile(dockerfile, None).unwrap();
            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    run: vec!["echo Hello".into()].into(),
                    ssh: vec![Ssh::default()],
                    ..Default::default()
                }
            );
        }
    }

    mod workdir {
        use super::*;
        use crate::GenerationContext;

        fn dockerfile(instructions: &[(DockerFileCommand, &str)]) -> DockerFile {
            DockerFile {
                lines: instructions
                    .iter()
                    .map(|(command, content)| {
                        DockerFileLine::Instruction(DockerFileInsctruction {
                            command: command.clone(),
                            content: content.to_string(),
                            options: vec![],
                        })
                    })
                    .collect(),
            }
        }

        #[test]
        fn single() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::WORKDIR, "/app"),
                ]),
                None,
            )
            .unwrap();

            assert!(dofigen.builders.is_empty());
            assert_eq_sorted!(dofigen.stage.workdir, Some("/app".to_string()));
        }

        #[test]
        fn single_between_env_and_copy() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::ARG, "X=1"),
                    (DockerFileCommand::ENV, "Y=2"),
                    (DockerFileCommand::WORKDIR, "/app"),
                    (DockerFileCommand::COPY, "file.txt ./"),
                    (DockerFileCommand::RUN, "echo hello"),
                ]),
                None,
            )
            .unwrap();

            // ARG, ENV and a leading WORKDIR are emitted before COPY and RUN by
            // the generator, so this stage must not be split.
            assert!(dofigen.builders.is_empty());
            assert_eq_sorted!(dofigen.stage.workdir, Some("/app".to_string()));
            assert_eq!(dofigen.stage.copy.len(), 1);
            assert_eq_sorted!(dofigen.stage.run.run, vec!["echo hello".to_string()]);
        }

        #[test]
        fn after_copy() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::COPY, "file.txt ./"),
                    (DockerFileCommand::WORKDIR, "/app"),
                ]),
                None,
            )
            .unwrap();

            assert_eq!(dofigen.builders.len(), 1);
            let builder = &dofigen.builders["runtime-builder-1"];
            assert_eq!(builder.copy.len(), 1);
            assert_eq!(builder.workdir, None);
            assert_eq!(
                dofigen.stage.from,
                FromContext::FromBuilder("runtime-builder-1".to_string())
            );
            assert!(dofigen.stage.copy.is_empty());
            assert_eq_sorted!(dofigen.stage.workdir, Some("/app".to_string()));
        }

        #[test]
        fn after_run() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::RUN, "echo build"),
                    (DockerFileCommand::WORKDIR, "/app"),
                ]),
                None,
            )
            .unwrap();

            assert_eq!(dofigen.builders.len(), 1);
            let builder = &dofigen.builders["runtime-builder-1"];
            assert_eq_sorted!(builder.run.run, vec!["echo build".to_string()]);
            assert_eq!(builder.workdir, None);
            assert_eq!(
                dofigen.stage.from,
                FromContext::FromBuilder("runtime-builder-1".to_string())
            );
            assert!(dofigen.stage.run.is_empty());
            assert_eq_sorted!(dofigen.stage.workdir, Some("/app".to_string()));
        }

        #[test]
        fn many() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::WORKDIR, "/one"),
                    (DockerFileCommand::WORKDIR, "/two"),
                    (DockerFileCommand::WORKDIR, "/three"),
                ]),
                None,
            )
            .unwrap();

            assert_eq!(dofigen.builders.len(), 2);
            assert_eq_sorted!(
                dofigen.builders["runtime-builder-1"].workdir,
                Some("/one".to_string())
            );
            let second = &dofigen.builders["runtime-builder-2"];
            assert_eq!(
                second.from,
                FromContext::FromBuilder("runtime-builder-1".to_string())
            );
            assert_eq_sorted!(second.workdir, Some("/two".to_string()));
            assert_eq!(
                dofigen.stage.from,
                FromContext::FromBuilder("runtime-builder-2".to_string())
            );
            assert_eq_sorted!(dofigen.stage.workdir, Some("/three".to_string()));
        }

        #[test]
        fn repeated_workdir_starts_a_new_stage() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::WORKDIR, "/app"),
                    (DockerFileCommand::WORKDIR, "/app"),
                ]),
                None,
            )
            .unwrap();

            assert_eq!(dofigen.builders.len(), 1);
            assert_eq_sorted!(
                dofigen.builders["runtime-builder-1"].workdir,
                Some("/app".to_string())
            );
            assert_eq!(
                dofigen.stage.from,
                FromContext::FromBuilder("runtime-builder-1".to_string())
            );
            assert_eq_sorted!(dofigen.stage.workdir, Some("/app".to_string()));
        }

        #[test]
        fn named_stage_inherited_by_another_stage() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04 AS base"),
                    (DockerFileCommand::WORKDIR, "/src"),
                    (DockerFileCommand::COPY, "app.txt ./"),
                    (DockerFileCommand::RUN, "echo build"),
                    (DockerFileCommand::WORKDIR, "/out"),
                    (DockerFileCommand::FROM, "base AS final"),
                    (DockerFileCommand::RUN, "echo final"),
                ]),
                None,
            )
            .unwrap();

            assert_eq!(dofigen.builders.len(), 2);
            let base_builder = &dofigen.builders["base-builder-1"];
            assert_eq_sorted!(base_builder.workdir, Some("/src".to_string()));
            assert_eq!(base_builder.copy.len(), 1);
            assert_eq_sorted!(base_builder.run.run, vec!["echo build".to_string()]);
            let base = &dofigen.builders["base"];
            assert_eq!(
                base.from,
                FromContext::FromBuilder("base-builder-1".to_string())
            );
            assert_eq_sorted!(base.workdir, Some("/out".to_string()));
            assert_eq!(
                dofigen.stage.from,
                FromContext::FromBuilder("base".to_string())
            );
            assert_eq_sorted!(dofigen.stage.run.run, vec!["echo final".to_string()]);
        }

        #[test]
        fn after_root_run_keeps_root_user_for_next_run() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::USER, "0"),
                    (DockerFileCommand::RUN, "echo first"),
                    (DockerFileCommand::WORKDIR, "/app"),
                    (DockerFileCommand::RUN, "echo second"),
                ]),
                None,
            )
            .unwrap();

            assert_eq!(dofigen.builders.len(), 1);
            let builder = &dofigen.builders["runtime-builder-1"];
            assert_eq_sorted!(
                builder.root,
                Some(Run {
                    run: vec!["echo first".to_string()],
                    ..Default::default()
                })
            );
            assert!(builder.workdir.is_none());
            assert_eq!(
                dofigen.stage.from,
                FromContext::FromBuilder("runtime-builder-1".to_string())
            );
            assert_eq_sorted!(dofigen.stage.workdir, Some("/app".to_string()));
            assert_eq_sorted!(
                dofigen.stage.root,
                Some(Run {
                    run: vec!["echo second".to_string()],
                    ..Default::default()
                })
            );
        }

        #[test]
        fn generated_dockerfile_keeps_workdir_order() {
            let dofigen = Dofigen::from_dockerfile(
                dockerfile(&[
                    (DockerFileCommand::FROM, "ubuntu:25.04"),
                    (DockerFileCommand::WORKDIR, "/src"),
                    (DockerFileCommand::COPY, "file.txt ./"),
                    (DockerFileCommand::RUN, "echo first"),
                    (DockerFileCommand::WORKDIR, "/app"),
                    (DockerFileCommand::RUN, "echo second"),
                ]),
                None,
            )
            .unwrap();

            let generated = GenerationContext::from(dofigen)
                .generate_dockerfile()
                .unwrap();
            let positions: Vec<usize> = [
                "WORKDIR /src",
                "COPY",
                "RUN echo first",
                "FROM runtime-builder-1 AS runtime",
                "WORKDIR /app",
                "RUN echo second",
            ]
            .iter()
            .map(|instruction| {
                generated.find(instruction).unwrap_or_else(|| {
                    panic!("Instruction '{instruction}' not found in:\n{generated}")
                })
            })
            .collect();

            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }
    mod expose {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::EXPOSE,
                        content: "80".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.expose,
                vec![Port {
                    port: 80,
                    protocol: None,
                }]
            );
        }

        #[test]
        fn multiple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::EXPOSE,
                        content: "80".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::EXPOSE,
                        content: "443".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.expose,
                vec![
                    Port {
                        port: 80,
                        protocol: None,
                    },
                    Port {
                        port: 443,
                        protocol: None,
                    }
                ]
            );
        }

        #[test]
        fn from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as test".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::EXPOSE,
                        content: "80".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "test".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.expose,
                vec![Port {
                    port: 80,
                    protocol: None,
                }]
            );
        }
    }

    mod volume {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::VOLUME,
                        content: "/data".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.volume, vec!["/data".to_string()]);
        }

        #[test]
        fn multiple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::VOLUME,
                        content: "/data".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::VOLUME,
                        content: "/app".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.volume,
                vec!["/data".to_string(), "/app".to_string()]
            );
        }

        #[test]
        fn json_array() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::VOLUME,
                        content: r#"["/data", "/app"]"#.to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.volume,
                vec!["/data".to_string(), "/app".to_string()]
            );
        }

        #[test]
        fn from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as test".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::VOLUME,
                        content: "/data".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "test".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.volume, vec!["/data".to_string()]);
        }
    }

    mod shell {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::SHELL,
                        content: r#"["/bin/sh", "-c"]"#.to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::RUN,
                        content: "echo coucou".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.stage.run,
                Run {
                    shell: vec!["/bin/sh".to_string(), "-c".to_string()],
                    run: vec!["echo coucou".to_string()],
                    ..Default::default()
                }
            );
        }
    }

    mod healthcheck {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::HEALTHCHECK,
                        content: "/check.sh".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.healthcheck,
                Some(Healthcheck {
                    cmd: "/check.sh".to_string(),
                    ..Default::default()
                })
            );
        }

        #[test]
        fn multiple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::HEALTHCHECK,
                        content: "/check.sh".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::HEALTHCHECK,
                        content: "/new_check.sh".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.healthcheck,
                Some(Healthcheck {
                    cmd: "/new_check.sh".to_string(),
                    ..Default::default()
                })
            );
        }

        #[test]
        fn json_array() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::HEALTHCHECK,
                        content: r#"["/check.sh", "--test"]"#.to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.healthcheck,
                Some(Healthcheck {
                    cmd: "/check.sh --test".to_string(),
                    ..Default::default()
                })
            );
        }

        #[test]
        fn from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as test".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::HEALTHCHECK,
                        content: "/check.sh".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "test".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.healthcheck,
                Some(Healthcheck {
                    cmd: "/check.sh".to_string(),
                    ..Default::default()
                })
            );
        }
    }

    mod cmd {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::CMD,
                        content: "--help".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.cmd, vec!["--help".to_string()]);
        }

        #[test]
        fn multiple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::CMD,
                        content: "--help".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::CMD,
                        content: "gen".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.cmd, vec!["gen".to_string()]);
        }

        #[test]
        fn json_array() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::CMD,
                        content: r#"["gen", "--help"]"#.to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.cmd, vec!["gen".to_string(), "--help".to_string()]);
        }

        #[test]
        fn from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as test".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::CMD,
                        content: "--help".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "test".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.cmd, vec!["--help".to_string()]);
        }
    }

    mod entrypoint {
        use super::*;

        #[test]
        fn simple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ENTRYPOINT,
                        content: "/entrypoint.sh".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.entrypoint, vec!["/entrypoint.sh".to_string()]);
        }

        #[test]
        fn multiple() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ENTRYPOINT,
                        content: "/entrypoint.sh".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ENTRYPOINT,
                        content: "/new_entrypoint.sh".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.entrypoint, vec!["/new_entrypoint.sh".to_string()]);
        }

        #[test]
        fn json_array() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ENTRYPOINT,
                        content: r#"["/entrypoint.sh", "-c"]"#.to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(
                dofigen.entrypoint,
                vec!["/entrypoint.sh".to_string(), "-c".to_string()]
            );
        }

        #[test]
        fn from_builder() {
            let dockerfile = DockerFile {
                lines: vec![
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "ubuntu:25.04 as test".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::ENTRYPOINT,
                        content: "/entrypoint.sh".to_string(),
                        options: vec![],
                    }),
                    DockerFileLine::Instruction(DockerFileInsctruction {
                        command: DockerFileCommand::FROM,
                        content: "test".to_string(),
                        options: vec![],
                    }),
                ],
            };
            let dockerignore = None;

            let dofigen = Dofigen::from_dockerfile(dockerfile, dockerignore).unwrap();

            assert_eq_sorted!(dofigen.entrypoint, vec!["/entrypoint.sh".to_string()]);
        }
    }
}
