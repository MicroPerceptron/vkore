//! Generate with the real model on Core ML.
//!
//! `chat <model.gguf> <gpu|ane> <complete|chat> <prompt> [tokens]`

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("this example needs Core ML");
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), String> {
    use std::io::Write;
    use std::path::Path;
    use std::time::Instant;
    use virtio_accel_coreml::{CoreMlAccelerator, CoreMlComputeUnits};
    use vkore_lfm::model::{LAYOUT, Model};
    use vkore_lfm::run::Device;
    use vkore_lfm::sample::next;
    use vkore_lfm::tokenizer::Tokenizer;
    use vkore_lfm::{load, prompt};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path, policy, mode, text, rest @ ..] = args.as_slice() else {
        return Err("usage: chat <model.gguf> <gpu|ane> <complete|chat> <prompt> [tokens]".into());
    };
    let limit: usize = rest.first().and_then(|n| n.parse().ok()).unwrap_or(64);
    let units = match policy.as_str() {
        "gpu" => CoreMlComputeUnits::CpuAndGpu,
        "ane" => CoreMlComputeUnits::CpuAndNeuralEngine,
        _ => return Err("say gpu or ane".into()),
    };
    let file = load::File::open(Path::new(path))?;
    let tokenizer = Tokenizer::from_gguf(file.gguf())?;
    let ids = match mode.as_str() {
        "complete" => prompt::completion(&tokenizer, text)?,
        "chat" => prompt::chat(&tokenizer, None, text)?,
        _ => return Err("say complete or chat".into()),
    };
    let end = tokenizer.control("<|im_end|>")?;

    let backend =
        CoreMlAccelerator::new_tosa_with_compute_units(units).map_err(|e| format!("{e:?}"))?;
    let device = Device::new(&backend)?;
    let began = Instant::now();
    let mut model = Model::load(&device, file, LAYOUT, |done, all| {
        eprint!("\rloading block {done}/{all}");
    })?;
    eprintln!(
        "\rloaded in {:.1} s            ",
        began.elapsed().as_secs_f64()
    );
    let began = Instant::now();
    model.warm_up()?;
    eprintln!("warmed up in {:.1} s", began.elapsed().as_secs_f64());

    let began = Instant::now();
    let mut hidden = model.read(&ids)?;
    let prefill = began.elapsed().as_secs_f64();
    let mut seen = ids.clone();
    let mut produced = 0;
    // Milliseconds from asking for each token to having read it.
    let mut times = Vec::new();
    let began = Instant::now();
    let mut out = std::io::stdout();
    loop {
        let token = next(&model.scores(&hidden)?, &seen);
        if token == end || produced == limit {
            break;
        }
        out.write_all(&tokenizer.decode(token))
            .map_err(|e| e.to_string())?;
        out.flush().map_err(|e| e.to_string())?;
        seen.push(token);
        produced += 1;
        if produced == limit || model.position() + 1 >= LAYOUT.context {
            break;
        }
        let step = Instant::now();
        hidden = model.read(&[token])?;
        times.push(step.elapsed().as_secs_f64() * 1e3);
    }
    let decode = began.elapsed().as_secs_f64();
    println!();
    eprintln!(
        "read {} tokens in {prefill:.2} s ({:.0}/s); wrote {produced} in {decode:.2} s ({:.1}/s)",
        ids.len(),
        ids.len() as f64 / prefill,
        produced as f64 / decode,
    );
    times.sort_by(f64::total_cmp);
    if let (Some(median), Some(slowest)) = (times.get(times.len() / 2), times.last()) {
        eprintln!("one token through the blocks: median {median:.1} ms, slowest {slowest:.0} ms");
    }
    Ok(())
}
