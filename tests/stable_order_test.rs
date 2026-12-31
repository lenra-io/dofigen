use dofigen_lib::lock::{DockerTag, LockFile, ResourceVersion};
use dofigen_lib::*;
use std::collections::{HashMap, HashSet};

const CONFIG: &str = r#"globalArg:
  Z_GLOBAL: z
  A_GLOBAL: a
  M_GLOBAL: m
builders:
  builder-z:
    fromImage:
      path: alpine
    env:
      Z_BUILD_ENV: z
      A_BUILD_ENV: a
    arg:
      Z_BUILD_ARG: z
      A_BUILD_ARG: a
    label:
      z.build.label: z
      a.build.label: a
  builder-a:
    fromImage:
      path: alpine
fromImage:
  path: alpine
env:
  Z_ENV: z
  A_ENV: a
  M_ENV: m
arg:
  Z_ARG: z
  A_ARG: a
label:
  z.label: z
  a.label: a
"#;

fn parse() -> Dofigen {
    DofigenContext::new().parse_from_string(CONFIG).unwrap()
}

#[test]
fn dockerfile_generation_does_not_depend_on_map_iteration_order() {
    let dockerfiles = (0..20)
        .map(|_| {
            GenerationContext::from(parse())
                .generate_dockerfile()
                .unwrap()
        })
        .collect::<HashSet<_>>();

    assert_eq!(dockerfiles.len(), 1);
    let dockerfile = dockerfiles.iter().next().unwrap();

    let a_env = dockerfile.find("A_ENV=\"a\"").unwrap();
    let z_env = dockerfile.find("Z_ENV=\"z\"").unwrap();
    assert!(a_env < z_env, "ENV entries must be sorted by key");
}

#[test]
fn effective_serialization_does_not_depend_on_map_iteration_order() {
    let effective_contents = (0..20)
        .map(|_| generate_effective_content(&parse()).unwrap())
        .collect::<HashSet<_>>();

    assert_eq!(effective_contents.len(), 1);
    let effective = effective_contents.iter().next().unwrap();

    let a_env = effective.find("A_ENV:").unwrap();
    let z_env = effective.find("Z_ENV:").unwrap();
    assert!(a_env < z_env, "effective YAML map keys must be sorted");

    let reparsed = DofigenContext::new().parse_from_string(effective).unwrap();
    assert_eq!(reparsed, parse());
    assert_eq!(&generate_effective_content(&reparsed).unwrap(), effective);
}

fn lockfile() -> LockFile {
    LockFile {
        effective: "env:\n  Z_ENV: z\n  A_ENV: a\n".to_string(),
        images: HashMap::from([
            (
                "registry.example.com".to_string(),
                HashMap::from([(
                    "team".to_string(),
                    HashMap::from([(
                        "app".to_string(),
                        HashMap::from([
                            (
                                "v2".to_string(),
                                DockerTag {
                                    digest: "sha256:2".to_string(),
                                },
                            ),
                            (
                                "v1".to_string(),
                                DockerTag {
                                    digest: "sha256:1".to_string(),
                                },
                            ),
                        ]),
                    )]),
                )]),
            ),
            (
                "docker.io".to_string(),
                HashMap::from([(
                    "library".to_string(),
                    HashMap::from([(
                        "alpine".to_string(),
                        HashMap::from([
                            (
                                "latest".to_string(),
                                DockerTag {
                                    digest: "sha256:3".to_string(),
                                },
                            ),
                            (
                                "3.20".to_string(),
                                DockerTag {
                                    digest: "sha256:4".to_string(),
                                },
                            ),
                        ]),
                    )]),
                )]),
            ),
        ]),
        resources: HashMap::from([
            (
                "z.yml".to_string(),
                ResourceVersion {
                    hash: "hash-z".to_string(),
                    content: "z".to_string(),
                },
            ),
            (
                "a.yml".to_string(),
                ResourceVersion {
                    hash: "hash-a".to_string(),
                    content: "a".to_string(),
                },
            ),
        ]),
    }
}

#[test]
fn lockfile_serialization_is_sorted_and_round_trips() {
    let serialized_lockfiles = (0..20)
        .map(|_| serde_yaml::to_string(&lockfile()).unwrap())
        .collect::<HashSet<_>>();

    assert_eq!(serialized_lockfiles.len(), 1);
    let serialized = serialized_lockfiles.iter().next().unwrap();

    assert!(
        serialized.find("docker.io:").unwrap() < serialized.find("registry.example.com:").unwrap()
    );
    assert!(serialized.find("3.20").unwrap() < serialized.find("latest:").unwrap());
    assert!(serialized.find("a.yml:").unwrap() < serialized.find("z.yml:").unwrap());

    let reparsed: LockFile = serde_yaml::from_str(serialized).unwrap();
    assert_eq!(&serde_yaml::to_string(&reparsed).unwrap(), serialized);
}

#[test]
fn existing_lockfile_fixtures_round_trip() {
    for fixture in [
        "tests/cases/simple.lock",
        "tests/cases/simple.permissive.lock",
    ] {
        let content = std::fs::read_to_string(fixture).unwrap();
        let lockfile: LockFile = serde_yaml::from_str(&content).unwrap();
        let serialized = serde_yaml::to_string(&lockfile).unwrap();
        assert_eq!(
            serialized, content,
            "lockfile fixture serialization changed for {fixture}"
        );
        let reparsed: LockFile = serde_yaml::from_str(&serialized).unwrap();
        let reserialized = serde_yaml::to_string(&reparsed).unwrap();
        assert_eq!(
            serialized, reserialized,
            "unstable lockfile round-trip for {fixture}"
        );
    }
}
