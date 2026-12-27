#[cfg(feature = "permissive")]
use crate::OneOrMany;
use crate::{DofigenContext, Error, Result, dofigen_struct::*};
use relative_path::RelativePath;
#[cfg(feature = "json_schema")]
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use std::iter;
use struct_patch::Merge;

/// Parses a Dofigen configuration after validating its stop signals.
///
/// Flattened `Option` fields make serde silently ignore deserialization
/// errors, so an invalid runtime `stopSignal` would otherwise be dropped.
pub(crate) fn parse_dofigen_extend(input: &str) -> Result<Extend<DofigenPatch>> {
    validate_stop_signals(input)?;
    serde_yaml::from_str(input).map_err(Error::from)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StopSignalCheck {
    #[serde(rename = "stopSignal")]
    stop_signal: Option<StopSignal>,
}

fn validate_stop_signals(input: &str) -> Result<()> {
    let value: serde_yaml::Value = serde_yaml::from_str(input).map_err(Error::from)?;
    let Some(root) = value.as_mapping() else {
        return Ok(());
    };
    serde_yaml::from_value::<StopSignalCheck>(value.clone()).map_err(Error::from)?;
    let builders = root
        .get("builders")
        .or_else(|| root.get("builder"))
        .and_then(serde_yaml::Value::as_mapping);
    for stage in builders
        .into_iter()
        .flat_map(|builders| builders.values())
        .filter(|stage| stage.is_mapping())
    {
        serde_yaml::from_value::<StopSignalCheck>(stage.clone()).map_err(Error::from)?;
    }
    Ok(())
}

#[cfg(feature = "permissive")]
type VecType<T> = OneOrMany<T>;

#[cfg(not(feature = "permissive"))]
type VecType<T> = Vec<T>;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
// #[serde(deny_unknown_fields)]
#[serde(default)]
#[cfg_attr(
    feature = "json_schema",
    derive(JsonSchema),
    schemars(rename = "Extend<{T}>", default)
)]
pub struct Extend<T: Default + Merge> {
    #[serde(alias = "extends")]
    pub extend: VecType<Resource>,

    // Can't use #[serde(flatten)] because of nested flattening is not managed by serde
    #[serde(flatten)]
    pub value: T,
}

impl<P> Extend<P>
where
    P: Default + DeserializeOwned + Clone + Merge,
{
    pub fn merge(&self, context: &mut DofigenContext) -> Result<P> {
        if self.extend.is_empty() {
            return Ok(self.value.clone().into());
        }

        // load extends files
        let merged: Option<P> = self
            .extend
            .iter()
            .map(|extend| {
                let ret = extend.load::<Self>(context)?.merge(context)?;
                context.pop_resource_stack();
                Ok(ret)
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .chain(iter::once(self.value.clone()))
            .reduce(|a, b| a.merge(b));

        Ok(merged.expect("Since we have at least one value, we should have a merged value"))
    }
}

impl Resource {
    fn load_resource_content(&self, context: &mut DofigenContext) -> Result<String> {
        let resource = match self {
            Resource::File(path) => {
                if path.is_absolute() {
                    Resource::File(path.clone())
                } else {
                    if let Some(current_resource) = context.current_resource() {
                        match current_resource {
                            Resource::File(file) => {
                                let current_file_relative_path =
                                    RelativePath::from_path(file).map_err(Error::display)?;
                                let relative_path =
                                    RelativePath::from_path(path).map_err(Error::display)?;
                                let relative_path = current_file_relative_path
                                    .join("..")
                                    .join_normalized(relative_path);
                                Resource::File(relative_path.to_path(""))
                            }
                            Resource::Url(url) => {
                                Resource::Url(url.join(path.to_str().unwrap()).unwrap())
                            }
                        }
                    } else {
                        Resource::File(path.clone())
                    }
                }
            }
            Resource::Url(url) => Resource::Url(url.clone()),
        };

        // push the resource to the stack
        context.push_resource_stack(resource.clone())?;

        // load the resource content
        context.get_resource_content(resource)
    }

    pub fn load<T>(&self, context: &mut DofigenContext) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let content = self.load_resource_content(context)?;
        validate_stop_signals(&content)?;
        Ok(serde_yaml::from_str(content.as_str()).map_err(|err| {
            Error::Custom(format!(
                "Could not deserialize resource {:?}: {}",
                self, err
            ))
        })?)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions_sorted::assert_eq_sorted;

    mod deserialize {
        use super::*;
        use struct_patch::Patch;

        mod extend {

            use super::*;

            #[derive(Deserialize, Debug, Clone, PartialEq, Default, Patch)]
            #[patch(
                attribute(derive(Deserialize, Debug, Clone, PartialEq, Default)),
                attribute(serde(default))
            )]
            struct TestStruct {
                pub name: Option<String>,
                #[serde(flatten)]
                #[patch(name = "TestSubStructPatch", attribute(serde(flatten)))]
                pub sub: TestSubStruct,
            }

            #[derive(Deserialize, Debug, Clone, PartialEq, Default, Patch)]
            #[patch(
                attribute(derive(Deserialize, Debug, Clone, PartialEq, Default)),
                attribute(serde(deny_unknown_fields, default))
            )]
            struct TestSubStruct {
                pub level: u16,
            }

            #[test]
            fn empty() {
                let data = r#"{}"#;

                let extend_image: Extend<TestStructPatch> = serde_yaml::from_str(data).unwrap();

                assert_eq_sorted!(
                    extend_image,
                    Extend {
                        value: TestStructPatch {
                            sub: Some(TestSubStructPatch::default()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                );
            }

            #[test]
            fn only_name() {
                let data = "name: ok";

                let extend: Extend<TestStructPatch> = serde_yaml::from_str(data).unwrap();

                assert_eq_sorted!(
                    extend,
                    Extend {
                        value: TestStructPatch {
                            name: Some(Some("ok".into())),
                            sub: Some(TestSubStructPatch::default()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                );
            }

            #[test]
            fn only_sub() {
                let data = "level: 1";

                let extend: Extend<TestStructPatch> = serde_yaml::from_str(data).unwrap();

                assert_eq_sorted!(
                    extend,
                    Extend {
                        value: TestStructPatch {
                            sub: Some(TestSubStructPatch {
                                level: Some(1),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                );

                let merged = extend.merge(&mut DofigenContext::new()).unwrap();

                let mut resulting = TestStruct::default();
                resulting.apply(merged);

                assert_eq_sorted!(
                    resulting,
                    TestStruct {
                        name: None,
                        sub: TestSubStruct { level: 1 },
                    }
                );
            }
        }

        mod extend_dofigen {
            use super::*;
            use crate::{DofigenPatch, ImageNamePatch, RunPatch, StagePatch};

            // #[ignore = "Not managed yet by serde because of multilevel flatten: https://serde.rs/field-attrs.html#flatten"]
            #[test]
            fn empty() {
                let data = r#"{}"#;

                let extend_image: Extend<DofigenPatch> = serde_yaml::from_str(data).unwrap();

                assert_eq_sorted!(
                    extend_image,
                    Extend {
                        value: DofigenPatch {
                            stage: Some(StagePatch {
                                run: Some(RunPatch::default()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                );
            }

            #[test]
            fn only_from() {
                let data = r#"
fromImage:
  path: ubuntu
"#;

                let extend_image: Extend<DofigenPatch> = serde_yaml::from_str(data).unwrap();

                assert_eq_sorted!(
                    extend_image,
                    Extend {
                        value: DofigenPatch {
                            stage: Some(StagePatch {
                                from: Some(FromContextPatch::FromImage(
                                    ImageNamePatch {
                                        path: Some("ubuntu".into()),
                                        version: Some(None),
                                        ..Default::default()
                                    }
                                    .into() // To manage permissive
                                )),
                                run: Some(RunPatch::default()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                );
            }
        }
    }
}
