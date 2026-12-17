//! The GPU question (#487): which GPU X-Plane renders with, and which of
//! the others XEarthLayer may encode on, asked by the setup wizard's GPU
//! step and by `xearthlayer config gpu`, on the GPUs the `gpu-detect`
//! preflight check found. What is saved is read back as the service reads
//! it, and only what selects the GPUs the user answered is kept, so
//! XEarthLayer never encodes on X-Plane's GPU unless it is named.

use console::style;
use dialoguer::{theme::ColorfulTheme, MultiSelect, Select};
use xearthlayer::system::{
    parse_gpu_devices, resolve_gpus, xplane_gpu, CompressorKind, GpuAdapter, GpuKind,
    HardwareProfile, XplaneGpu, GPU_DEVICES_AUTO, PCI_SELECTOR_PREFIX,
};

use crate::error::CliError;

/// What the encoding step writes (#487).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EncodingChoice {
    /// `texture.compressor`.
    pub(crate) compressor: String,
    /// `gpu.xplane_device`.
    pub(crate) xplane_device: String,
    /// `gpu.devices`.
    pub(crate) devices: String,
}

/// ISPC, with X-Plane's GPU as answered (empty when not asked).
pub(crate) fn ispc_choice(xplane_device: String) -> EncodingChoice {
    EncodingChoice {
        compressor: CompressorKind::Ispc.config_value().to_string(),
        xplane_device,
        devices: GPU_DEVICES_AUTO.to_string(),
    }
}

/// The real GPUs (never a software rasteriser) when there are two or more:
/// only then is there a question about which one renders X-Plane (#487).
/// Indices into `hw.adapters`; `None` means one GPU or none.
pub(crate) fn gpu_question(hw: &HardwareProfile) -> Option<Vec<usize>> {
    let real: Vec<usize> = hw
        .adapters
        .iter()
        .enumerate()
        .filter(|(_, a)| a.kind != GpuKind::Cpu)
        .map(|(i, _)| i)
        .collect();
    (real.len() >= 2).then_some(real)
}

/// The answer the X-Plane question starts on (#487, Ruling 35): the GPU
/// `xplane_device` names, when it reads back as that one GPU alone (never
/// assumed), as an index into `real`; else `real.len()`, "Not sure".
fn default_answer(hw: &HardwareProfile, real: &[usize], xplane_device: &str) -> usize {
    match xplane_gpu(&hw.adapters, xplane_device) {
        XplaneGpu::Known {
            index,
            assumed: false,
        } => real.iter().position(|&i| i == index).unwrap_or(real.len()),
        _ => real.len(),
    }
}

/// Asks which of the `real` GPUs (indices into `hw.adapters`, two or more)
/// renders X-Plane, starting on the one `xplane_device` names
/// ([`default_answer`]), then which of the others XEarthLayer may encode
/// on, and says what that writes (#487): the setup wizard's GPU step and
/// `xearthlayer config gpu`. `None` is "Not sure", which each caller
/// answers its own way: the wizard keeps ISPC, `config gpu` changes
/// nothing.
pub(crate) fn ask_gpus(
    theme: &ColorfulTheme,
    hw: &HardwareProfile,
    real: &[usize],
    xplane_device: &str,
) -> Result<Option<EncodingChoice>, CliError> {
    let mut items: Vec<String> = real.iter().map(|&i| hw.adapters[i].to_string()).collect();
    items.push("Not sure".to_string());
    let asked = Select::with_theme(theme)
        .with_prompt("Which GPU does X-Plane render with?")
        .items(&items)
        .default(default_answer(hw, real, xplane_device))
        .interact()
        .map_err(|e| CliError::Config(format!("Selection error: {}", e)))?;
    if asked == real.len() {
        return Ok(None);
    }
    let render = real[asked];

    let offered = offered_gpus(&hw.adapters, render);
    let chosen: Vec<usize> = if offered.is_empty() {
        Vec::new()
    } else {
        let labels: Vec<String> = offered
            .iter()
            .map(|&i| hw.adapters[i].to_string())
            .collect();
        let picked = MultiSelect::with_theme(theme)
            .with_prompt(
                "GPUs XEarthLayer may encode on (space to choose, enter to confirm; none keeps ISPC)",
            )
            .items(&labels)
            .interact()
            .map_err(|e| CliError::Config(format!("Selection error: {}", e)))?;
        picked.into_iter().map(|i| offered[i]).collect()
    };
    let (choice, note) = encoding_choice(hw, render, &offered, &chosen);
    if let Some(note) = note {
        println!("{}", style(note).yellow());
    }
    if choice.compressor == CompressorKind::Auto.config_value() {
        println!(
            "  {} auto: each tile on the CPU or the chosen GPUs, whichever finishes it first (gpu.devices = {})",
            style("✓").green(),
            choice.devices
        );
    } else {
        println!("  {} ISPC (CPU)", style("✓").green());
    }
    Ok(Some(choice))
}

/// The GPUs offered to XEarthLayer (#487), as indices into `adapters`:
/// every GPU but the one X-Plane renders with (`render`), and never a
/// software rasteriser.
fn offered_gpus(adapters: &[GpuAdapter], render: usize) -> Vec<usize> {
    adapters
        .iter()
        .enumerate()
        .filter(|(i, adapter)| *i != render && adapter.kind != GpuKind::Cpu)
        .map(|(i, _)| i)
        .collect()
}

/// How `gpu.xplane_device` names adapter `render` (#487): its full name
/// when that selects it alone and the file can hold it (no comma), else its
/// `pci:` address when the driver reports one and that selects it alone;
/// `None` when neither does (two GPUs of one name and no address).
fn xplane_selector(adapters: &[GpuAdapter], render: usize) -> Option<String> {
    let adapter = &adapters[render];
    let by_address =
        (!adapter.pci_bus.is_empty()).then(|| format!("{PCI_SELECTOR_PREFIX}{}", adapter.pci_bus));
    std::iter::once(adapter.name.clone())
        .chain(by_address)
        .find(|selector| {
            !selector.contains(',')
                && xplane_gpu(adapters, selector)
                    == XplaneGpu::Known {
                        index: render,
                        assumed: false,
                    }
        })
}

/// The GPUs `gpu.devices` selects, read back as the service reads the
/// configuration: `None` when `devices` does not parse or resolve.
fn read_back(adapters: &[GpuAdapter], xplane: &XplaneGpu, devices: &str) -> Option<Vec<usize>> {
    let parsed = parse_gpu_devices(devices).ok()?;
    let mut found = resolve_gpus(adapters, &parsed, xplane).ok()?.found;
    found.sort_unstable();
    Some(found)
}

/// What the step writes once X-Plane renders with adapter `render` and
/// `chosen` of `offered` are XEarthLayer's (#487), and a note when the
/// answer could not be written as given. X-Plane's GPU is saved by its full
/// name, or by its address when another GPU shares it; `auto` with
/// `gpu.devices = auto` when every offered GPU is chosen, with their list
/// (each entry its `config_value`) when some are; ISPC when none is.
///
/// A GPU whose name another GPU shares is written by its `pci:` address
/// when the driver reports one ([`GpuAdapter::config_value`],
/// [`xplane_selector`]); without one, two GPUs of one name cannot be told
/// apart. The choice is read back as the service reads it (`xplane_gpu`,
/// `resolve_gpus`) and only what selects the GPUs the user answered is
/// kept: XEarthLayer never encodes on X-Plane's GPU unless it is named.
fn encoding_choice(
    hw: &HardwareProfile,
    render: usize,
    offered: &[usize],
    chosen: &[usize],
) -> (EncodingChoice, Option<String>) {
    let adapters = &hw.adapters;
    let render_name = adapters[render].name.clone();

    // Saved only when it reads back to X-Plane's GPU alone: the pick
    // between two identical lines with no address carries no information.
    let selector = xplane_selector(adapters, render);
    let named_ok = selector.is_some();
    let (xplane_device, xplane) = match selector {
        Some(selector) => {
            let xplane = xplane_gpu(adapters, &selector);
            (selector, xplane)
        }
        None => (String::new(), xplane_gpu(adapters, "")),
    };
    let mut want = chosen.to_vec();
    want.sort_unstable();
    let unnamed_note = format!(
        "The configuration cannot tell {render_name} from another GPU of the same name, and its driver reports no PCI address, so it cannot say which renders X-Plane."
    );

    if chosen.is_empty() {
        return (
            ispc_choice(xplane_device),
            (!named_ok).then_some(unnamed_note),
        );
    }

    if !named_ok {
        // X-Plane's GPU cannot be named; `auto` leaves out whatever may be it.
        let auto = read_back(adapters, &xplane, GPU_DEVICES_AUTO).unwrap_or_default();
        let note = unnamed_note;
        if !auto.is_empty() && auto.iter().all(|i| want.contains(i)) {
            return (
                EncodingChoice {
                    compressor: CompressorKind::Auto.config_value().to_string(),
                    xplane_device,
                    devices: GPU_DEVICES_AUTO.to_string(),
                },
                Some(format!(
                    "{note} XEarthLayer uses only the GPUs that cannot be X-Plane's."
                )),
            );
        }
        return (
            ispc_choice(xplane_device),
            Some(format!(
                "{note} XEarthLayer leaves the GPUs alone and encodes on the CPU."
            )),
        );
    }

    if chosen.len() == offered.len()
        && read_back(adapters, &xplane, GPU_DEVICES_AUTO).as_deref() == Some(want.as_slice())
    {
        return (
            EncodingChoice {
                compressor: CompressorKind::Auto.config_value().to_string(),
                xplane_device,
                devices: GPU_DEVICES_AUTO.to_string(),
            },
            None,
        );
    }

    // A list: keep each entry that selects exactly its GPU.
    let mut entries: Vec<(usize, String)> = Vec::new();
    for &index in chosen {
        let entry = adapters[index].config_value(adapters);
        if read_back(adapters, &xplane, &entry).as_deref() == Some(&[index][..]) {
            entries.push((index, entry));
        }
    }
    let note = (entries.len() != chosen.len()).then(|| {
        "Some of the chosen GPUs share a name with another GPU, so the configuration cannot select them; XEarthLayer leaves those alone.".to_string()
    });
    if entries.is_empty() {
        return (ispc_choice(xplane_device), note);
    }
    let devices = entries
        .into_iter()
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>()
        .join(", ");
    (
        EncodingChoice {
            compressor: CompressorKind::Auto.config_value().to_string(),
            xplane_device,
            devices,
        },
        note,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, kind: GpuKind) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    fn three_gpus() -> HardwareProfile {
        HardwareProfile::new(vec![
            gpu("AMD Radeon 890M", GpuKind::Integrated),
            gpu("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            gpu("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            gpu("llvmpipe (LLVM 17)", GpuKind::Cpu),
        ])
    }

    fn profile(gpus: &[(&str, GpuKind)]) -> HardwareProfile {
        HardwareProfile::new(gpus.iter().map(|(n, k)| gpu(n, *k)).collect())
    }

    /// What the service finds from a choice: X-Plane's GPU and the GPUs
    /// XEarthLayer encodes on, with `gpu.devices` read as it reads it.
    fn service_reads(hw: &HardwareProfile, choice: &EncodingChoice) -> (XplaneGpu, Vec<usize>) {
        let xplane = xplane_gpu(&hw.adapters, &choice.xplane_device);
        if choice.compressor != "auto" {
            return (xplane, Vec::new());
        }
        let devices = parse_gpu_devices(&choice.devices).unwrap();
        let mut found = resolve_gpus(&hw.adapters, &devices, &xplane).unwrap().found;
        found.sort_unstable();
        (xplane, found)
    }

    fn assert_never_on_xplane(hw: &HardwareProfile, render: usize, choice: &EncodingChoice) {
        let (xplane, found) = service_reads(hw, choice);
        assert!(
            !found.contains(&render),
            "{choice:?} encodes on X-Plane's GPU"
        );
        for i in found {
            assert!(!xplane.may_be(i), "{choice:?}");
        }
    }

    #[test]
    fn only_real_gpus_make_the_question() {
        let asked = |gpus: &[(&str, GpuKind)]| gpu_question(&profile(gpus));
        assert_eq!(
            asked(&[
                ("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
                ("llvmpipe (LLVM 17)", GpuKind::Cpu)
            ]),
            None
        );
        assert_eq!(
            asked(&[
                ("AMD Radeon 890M", GpuKind::Integrated),
                ("llvmpipe (LLVM 17)", GpuKind::Cpu)
            ]),
            None
        );
        assert_eq!(
            asked(&[("NVIDIA GeForce RTX 5090", GpuKind::Discrete)]),
            None
        );
        assert_eq!(
            asked(&[
                ("AMD Radeon 890M", GpuKind::Integrated),
                ("llvmpipe (LLVM 17)", GpuKind::Cpu),
                ("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            ]),
            Some(vec![0, 2])
        );
    }

    #[test]
    fn the_gpu_x_plane_renders_with_and_software_rasterisers_are_not_offered() {
        let hw = three_gpus();
        assert_eq!(offered_gpus(&hw.adapters, 1), vec![0, 2]);
    }

    /// X-Plane's GPU is saved by its full name; all the others make `auto`
    /// with `gpu.devices = auto`, some of them `auto` with their list, which
    /// selects them again at startup; none keeps ISPC (#487).
    #[test]
    fn the_answers_make_x_planes_gpu_and_xearthlayers() {
        let hw = three_gpus();
        let offered = offered_gpus(&hw.adapters, 1);
        let (all, note) = encoding_choice(&hw, 1, &offered, &offered);
        assert_eq!(note, None);
        assert_eq!(
            all,
            EncodingChoice {
                compressor: "auto".to_string(),
                xplane_device: "NVIDIA GeForce RTX 5090".to_string(),
                devices: "auto".to_string(),
            }
        );
        let (some, _) = encoding_choice(&hw, 1, &offered, &[2]);
        assert_eq!(some.devices, "NVIDIA GeForce RTX 4090");
        assert_eq!(
            encoding_choice(&hw, 1, &offered, &[]).0,
            ispc_choice("NVIDIA GeForce RTX 5090".to_string())
        );
        assert_eq!(service_reads(&hw, &all).1, vec![0, 2]);
        assert_eq!(service_reads(&hw, &some).1, vec![2]);
    }

    #[test]
    fn two_gpus_of_one_name_never_put_xearthlayer_on_x_planes() {
        let hw = profile(&[
            ("AMD Radeon 890M", GpuKind::Integrated),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for (render, all_chosen) in [(1usize, true), (2, true), (1, false), (2, false)] {
            let offered = offered_gpus(&hw.adapters, render);
            let chosen: Vec<usize> = if all_chosen {
                offered.clone()
            } else {
                vec![3 - render] // the other 4090
            };
            let (choice, note) = encoding_choice(&hw, render, &offered, &chosen);
            assert_never_on_xplane(&hw, render, &choice);
            if choice.compressor == "auto" {
                let (_, found) = service_reads(&hw, &choice);
                assert!(!found.is_empty());
                assert!(found.iter().all(|i| chosen.contains(i)), "{choice:?}");
            }
            // The two lines are identical, so the pick says nothing: the name
            // is never saved, whichever one was picked.
            assert_eq!(choice.xplane_device, "", "{choice:?}");
            assert!(note.is_some(), "render {render}");
        }
        // Everything chosen, either way: the iGPU only.
        for render in [1, 2] {
            let offered = offered_gpus(&hw.adapters, render);
            let (choice, _) = encoding_choice(&hw, render, &offered, &offered);
            assert_eq!(service_reads(&hw, &choice).1, vec![0]);
        }
    }

    #[test]
    fn an_ambiguous_name_is_not_saved_even_when_nothing_is_chosen() {
        let hw = profile(&[
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for render in [0, 1] {
            let offered = offered_gpus(&hw.adapters, render);
            let (choice, note) = encoding_choice(&hw, render, &offered, &[]);
            assert_eq!(choice, ispc_choice(String::new()), "render {render}");
            assert!(note.is_some());
        }
    }

    #[test]
    fn a_name_the_file_cannot_read_back_is_not_saved() {
        let hw = profile(&[
            ("AMD Radeon 890M", GpuKind::Integrated),
            ("Odd GPU, rev 2", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let offered = offered_gpus(&hw.adapters, 1);
        let (choice, _) = encoding_choice(&hw, 1, &offered, &offered);
        assert_eq!(choice.xplane_device, "");
    }

    #[test]
    fn a_name_inside_another_never_puts_xearthlayer_on_x_planes() {
        let hw = profile(&[
            ("NVIDIA GeForce RTX 4070 Ti", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ]);
        // X-Plane on the 4070, XEarthLayer on the Ti.
        let offered = offered_gpus(&hw.adapters, 1);
        let (choice, _) = encoding_choice(&hw, 1, &offered, &offered);
        assert_never_on_xplane(&hw, 1, &choice);
        assert_eq!(service_reads(&hw, &choice).1, vec![0], "{choice:?}");
        // X-Plane on the Ti, XEarthLayer on the 4070: only the first match is
        // the Ti, so the 4070 is selected by its exact name.
        let offered = offered_gpus(&hw.adapters, 0);
        let (choice, _) = encoding_choice(&hw, 0, &offered, &offered);
        assert_never_on_xplane(&hw, 0, &choice);
    }

    #[test]
    fn ispc_writes_no_gpu_to_encode_on() {
        assert_eq!(
            ispc_choice(String::new()),
            EncodingChoice {
                compressor: "ispc".to_string(),
                xplane_device: String::new(),
                devices: "auto".to_string(),
            }
        );
    }

    fn addressed(name: &str, kind: GpuKind, pci_bus: &str) -> GpuAdapter {
        GpuAdapter {
            pci_bus: pci_bus.to_string(),
            ..gpu(name, kind)
        }
    }

    /// Two RTX 4090s with their addresses, and an integrated GPU.
    fn twins() -> HardwareProfile {
        HardwareProfile::new(vec![
            addressed("AMD Radeon 890M", GpuKind::Integrated, "0000:c4:00.0"),
            addressed("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.0"),
            addressed("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:02:00.0"),
        ])
    }

    /// X-Plane's GPU is written by name when the name selects it alone, by
    /// address when another GPU shares the name, and not at all when the
    /// driver gives no address (#487). Catches: a shared name written, an
    /// address written where a name does.
    #[test]
    fn x_planes_gpu_is_named_by_name_then_by_address() {
        let hw = twins();
        assert_eq!(
            xplane_selector(&hw.adapters, 0).as_deref(),
            Some("AMD Radeon 890M")
        );
        assert_eq!(
            xplane_selector(&hw.adapters, 2).as_deref(),
            Some("pci:0000:02:00.0")
        );
        let unaddressed = profile(&[
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        assert_eq!(xplane_selector(&unaddressed.adapters, 1), None);
    }

    /// With addresses, the pick between two identical lines is kept: X-Plane
    /// on one 4090, XEarthLayer on the other and the iGPU, read back as the
    /// service reads it (#487).
    #[test]
    fn two_gpus_of_one_name_are_told_apart_by_address() {
        let hw = twins();
        for render in [1usize, 2] {
            let other = 3 - render;
            let offered = offered_gpus(&hw.adapters, render);
            let (all, note) = encoding_choice(&hw, render, &offered, &offered);
            assert_eq!(note, None, "render {render}");
            assert_eq!(
                all.xplane_device,
                format!("pci:{}", hw.adapters[render].pci_bus)
            );
            assert_eq!(all.devices, "auto");
            let (xplane, found) = service_reads(&hw, &all);
            assert_eq!(
                xplane,
                XplaneGpu::Known {
                    index: render,
                    assumed: false
                }
            );
            assert_eq!(found, {
                let mut both = vec![0, other];
                both.sort_unstable();
                both
            });
            let (one, _) = encoding_choice(&hw, render, &offered, &[other]);
            assert_eq!(one.devices, format!("pci:{}", hw.adapters[other].pci_bus));
            assert_eq!(service_reads(&hw, &one).1, vec![other]);
            assert_never_on_xplane(&hw, render, &one);
        }
    }

    /// What the wizard and `config gpu` write for X-Plane's GPU is what
    /// the question starts on the next time (Ruling 36): the wizard passes
    /// the configured `gpu.xplane_device`, so Enter keeps the last answer;
    /// two GPUs of one name with no address start on "Not sure". Catches: a
    /// written selector that does not read back as that GPU alone.
    #[test]
    fn the_answer_written_is_the_answer_the_question_starts_on() {
        let unaddressed = profile(&[
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for hw in [twins(), three_gpus(), unaddressed] {
            let real = gpu_question(&hw).unwrap();
            for (position, &render) in real.iter().enumerate() {
                let offered = offered_gpus(&hw.adapters, render);
                let (written, _) = encoding_choice(&hw, render, &offered, &[]);
                let expected = if written.xplane_device.is_empty() {
                    real.len()
                } else {
                    position
                };
                assert_eq!(
                    default_answer(&hw, &real, &written.xplane_device),
                    expected,
                    "{}",
                    hw.adapters[render]
                );
            }
        }
    }

    /// The X-Plane question starts on the GPU the configuration names, when
    /// it names one alone, and on "Not sure" otherwise, so Enter keeps a
    /// known answer (#487, Ruling 35).
    #[test]
    fn the_x_plane_question_starts_on_the_gpu_it_knows() {
        let hw = twins();
        let real = gpu_question(&hw).unwrap();
        let not_sure = real.len();
        assert_eq!(default_answer(&hw, &real, "pci:0000:02:00.0"), 2);
        assert_eq!(default_answer(&hw, &real, "AMD Radeon 890M"), 0);
        assert_eq!(default_answer(&hw, &real, ""), not_sure, "assumed");
        assert_eq!(
            default_answer(&hw, &real, "NVIDIA GeForce RTX 4090"),
            not_sure,
            "either 4090"
        );
        assert_eq!(default_answer(&hw, &real, "Matrox"), not_sure, "no match");
        let mixed = three_gpus();
        let real = gpu_question(&mixed).unwrap();
        assert_eq!(
            default_answer(&mixed, &real, "NVIDIA GeForce RTX 4090"),
            2,
            "an index into the question's GPUs"
        );
    }
}
