//! Person segmentation with the bundled MediaPipe Selfie Segmenter model
//! (`client/frontend/public/camera/segment-worker.js`): a small interpreter for
//! exactly the operators that model uses, on the CPU, without any network.

/// Google MediaPipe Selfie Segmenter, float16, version 1 (Apache-2.0).
static MODEL: &[u8] = include_bytes!("../assets/selfie_segmenter.tflite");

/// Input and output are `SIDE` x `SIDE`.
pub(crate) const SIDE: usize = 256;

#[derive(Default, Clone)]
struct Tensor {
    h: usize,
    w: usize,
    c: usize,
    data: Vec<f32>,
}

impl Tensor {
    fn zeros(h: usize, w: usize, c: usize) -> Self {
        Self {
            h,
            w,
            c,
            data: vec![0.0; h * w * c],
        }
    }
}

enum Op {
    Conv {
        stride: usize,
        /// Per kernel cell and input channel, one row over the output channels.
        weights: Vec<f32>,
        kernel: (usize, usize),
        bias: Vec<f32>,
    },
    Depthwise {
        stride: usize,
        weights: Vec<f32>,
        kernel: (usize, usize),
        bias: Vec<f32>,
    },
    /// Stride 2, kernel 2x2, one output channel.
    Upconv {
        weights: Vec<f32>,
        bias: f32,
    },
    Relu,
    HardSwish,
    Sigmoid,
    /// Mean over the whole picture.
    Pool,
    /// To twice the size, half-pixel centres.
    Resize,
    Add,
    Mul,
}

struct Step {
    op: Op,
    inputs: Vec<usize>,
    output: usize,
}

pub(crate) struct Segmenter {
    steps: Vec<Step>,
    /// For each tensor, the last step that reads it.
    last_use: Vec<usize>,
    input: usize,
    output: usize,
}

impl Segmenter {
    pub(crate) fn new() -> Result<Self, String> {
        load(MODEL).ok_or_else(|| "the bundled segmentation model is invalid".to_owned())
    }

    /// Takes `SIDE * SIDE` RGB pixels (0 to 1) and returns the confidence that
    /// each one shows a person.
    pub(crate) fn run(&self, rgb: Vec<f32>) -> Vec<f32> {
        assert_eq!(rgb.len(), SIDE * SIDE * 3);
        let mut tensors = vec![Tensor::default(); self.last_use.len()];
        tensors[self.input] = Tensor {
            h: SIDE,
            w: SIDE,
            c: 3,
            data: rgb,
        };
        for (i, step) in self.steps.iter().enumerate() {
            let a = &tensors[step.inputs[0]];
            let out = match &step.op {
                Op::Conv {
                    stride,
                    weights,
                    kernel,
                    bias,
                } => conv(a, *stride, weights, *kernel, bias),
                Op::Depthwise {
                    stride,
                    weights,
                    kernel,
                    bias,
                } => depthwise(a, *stride, weights, *kernel, bias),
                Op::Upconv { weights, bias } => upconv(a, weights, *bias),
                Op::Relu => map(a, |x| x.max(0.0)),
                Op::HardSwish => map(a, |x| x * (x + 3.0).clamp(0.0, 6.0) / 6.0),
                Op::Sigmoid => map(a, |x| 1.0 / (1.0 + (-x).exp())),
                Op::Pool => pool(a),
                Op::Resize => resize(a),
                Op::Add => zip(a, &tensors[step.inputs[1]], |x, y| x + y),
                Op::Mul => zip(a, &tensors[step.inputs[1]], |x, y| x * y),
            };
            for &input in &step.inputs {
                if self.last_use[input] == i {
                    tensors[input] = Tensor::default();
                }
            }
            tensors[step.output] = out;
        }
        std::mem::take(&mut tensors[self.output].data)
    }
}

fn map(a: &Tensor, f: impl Fn(f32) -> f32) -> Tensor {
    Tensor {
        data: a.data.iter().map(|&x| f(x)).collect(),
        ..*a
    }
}

/// Element by element, or `b` per channel when it is one pixel.
fn zip(a: &Tensor, b: &Tensor, f: impl Fn(f32, f32) -> f32) -> Tensor {
    let data = if b.h == 1 && b.w == 1 {
        let rows = a.data.chunks_exact(a.c);
        rows.flat_map(|row| row.iter().zip(&b.data).map(|(&x, &y)| f(x, y)))
            .collect()
    } else {
        a.data.iter().zip(&b.data).map(|(&x, &y)| f(x, y)).collect()
    };
    Tensor { data, ..*a }
}

fn pool(a: &Tensor) -> Tensor {
    let mut out = Tensor::zeros(1, 1, a.c);
    for row in a.data.chunks_exact(a.c) {
        out.data.iter_mut().zip(row).for_each(|(s, x)| *s += x);
    }
    let n = (a.h * a.w) as f32;
    out.data.iter_mut().for_each(|s| *s /= n);
    out
}

/// TensorFlow's SAME padding: output size and cells before the picture.
fn same(size: usize, kernel: usize, stride: usize) -> (usize, usize) {
    let out = size.div_ceil(stride);
    (out, ((out - 1) * stride + kernel).saturating_sub(size) / 2)
}

/// Calls `f(output offset, input offset, kernel cell)` for each covered cell.
fn slide(
    a: &Tensor,
    stride: usize,
    (kh, kw): (usize, usize),
    out_c: usize,
    mut f: impl FnMut(usize, usize, usize),
) -> (usize, usize) {
    let ((oh, top), (ow, left)) = (same(a.h, kh, stride), same(a.w, kw, stride));
    for y in 0..oh {
        for x in 0..ow {
            for ky in 0..kh {
                let iy = (y * stride + ky).wrapping_sub(top);
                for kx in 0..kw {
                    let ix = (x * stride + kx).wrapping_sub(left);
                    if iy < a.h && ix < a.w {
                        f((y * ow + x) * out_c, (iy * a.w + ix) * a.c, ky * kw + kx);
                    }
                }
            }
        }
    }
    (oh, ow)
}

fn filled(a: &Tensor, stride: usize, kernel: (usize, usize), bias: &[f32]) -> Tensor {
    let (h, w) = (same(a.h, kernel.0, stride).0, same(a.w, kernel.1, stride).0);
    Tensor {
        h,
        w,
        c: bias.len(),
        data: bias.repeat(h * w),
    }
}

fn conv(
    a: &Tensor,
    stride: usize,
    weights: &[f32],
    kernel: (usize, usize),
    bias: &[f32],
) -> Tensor {
    let mut out = filled(a, stride, kernel, bias);
    let oc = bias.len();
    let data = &mut out.data;
    slide(a, stride, kernel, oc, |o, i, cell| {
        let out = &mut data[o..o + oc];
        let rows = weights[cell * a.c * oc..(cell + 1) * a.c * oc].chunks_exact(oc);
        for (&x, row) in a.data[i..i + a.c].iter().zip(rows) {
            out.iter_mut().zip(row).for_each(|(s, w)| *s += x * w);
        }
    });
    out
}

fn depthwise(
    a: &Tensor,
    stride: usize,
    weights: &[f32],
    kernel: (usize, usize),
    bias: &[f32],
) -> Tensor {
    let mut out = filled(a, stride, kernel, bias);
    let c = a.c;
    let data = &mut out.data;
    slide(a, stride, kernel, c, |o, i, cell| {
        let inputs = a.data[i..i + c]
            .iter()
            .zip(&weights[cell * c..(cell + 1) * c]);
        for (s, (x, w)) in data[o..o + c].iter_mut().zip(inputs) {
            *s += x * w;
        }
    });
    out
}

fn upconv(a: &Tensor, weights: &[f32], bias: f32) -> Tensor {
    let mut out = Tensor::zeros(a.h * 2, a.w * 2, 1);
    for y in 0..a.h {
        for x in 0..a.w {
            let px = &a.data[(y * a.w + x) * a.c..][..a.c];
            for (cell, w) in weights.chunks_exact(a.c).enumerate() {
                let sum: f32 = px.iter().zip(w).map(|(x, w)| x * w).sum();
                out.data[(y * 2 + cell / 2) * a.w * 2 + x * 2 + cell % 2] = sum + bias;
            }
        }
    }
    out
}

fn resize(a: &Tensor) -> Tensor {
    let mut out = Tensor::zeros(a.h * 2, a.w * 2, a.c);
    let place = |o: usize, size: usize| {
        let at = ((o as f32 + 0.5) / 2.0 - 0.5).max(0.0);
        let i = (at as usize).min(size - 1);
        (i, (i + 1).min(size - 1), at - i as f32)
    };
    for y in 0..out.h {
        let (y0, y1, fy) = place(y, a.h);
        for x in 0..out.w {
            let (x0, x1, fx) = place(x, a.w);
            let px = |y: usize, x: usize| &a.data[(y * a.w + x) * a.c..][..a.c];
            let (p, q, r, s) = (px(y0, x0), px(y0, x1), px(y1, x0), px(y1, x1));
            let at = (y * out.w + x) * a.c;
            for (c, o) in out.data[at..at + a.c].iter_mut().enumerate() {
                let up = p[c] + (q[c] - p[c]) * fx;
                let down = r[c] + (s[c] - r[c]) * fx;
                *o = up + (down - up) * fy;
            }
        }
    }
    out
}

/// A FlatBuffers table in the model file.
#[derive(Clone, Copy)]
struct Table<'a> {
    file: &'a [u8],
    at: usize,
}

impl<'a> Table<'a> {
    fn bytes<const N: usize>(file: &[u8], at: usize) -> Option<[u8; N]> {
        file.get(at..at.checked_add(N)?)?.try_into().ok()
    }

    fn word(file: &[u8], at: usize) -> Option<usize> {
        Some(u32::from_le_bytes(Self::bytes(file, at)?) as usize)
    }

    fn root(file: &'a [u8]) -> Option<Self> {
        let at = Self::word(file, 0)?;
        Some(Self { file, at })
    }

    /// Where field `i` is stored; `None` when it has its default.
    fn field(self, i: usize) -> Option<usize> {
        let back = i32::from_le_bytes(Self::bytes(self.file, self.at)?);
        let vtable = usize::try_from(self.at as i64 - i64::from(back)).ok()?;
        let entry = |at| Some(u16::from_le_bytes(Self::bytes(self.file, at)?) as usize);
        if 4 + 2 * i >= entry(vtable)? {
            return None;
        }
        match entry(vtable + 4 + 2 * i)? {
            0 => None,
            offset => Some(self.at + offset),
        }
    }

    fn byte(self, i: usize) -> usize {
        let at = self.field(i).and_then(|at| self.file.get(at));
        at.map_or(0, |&b| usize::from(b))
    }

    fn int(self, i: usize) -> usize {
        self.field(i)
            .and_then(|at| Self::word(self.file, at))
            .unwrap_or(0)
    }

    fn table(self, i: usize) -> Option<Self> {
        let at = self.field(i)?;
        let at = at + Self::word(self.file, at)?;
        Some(Self { at, ..self })
    }

    fn vector(self, i: usize) -> Option<(usize, usize)> {
        let v = self.table(i)?.at;
        Some((v + 4, Self::word(self.file, v)?))
    }

    fn ints(self, i: usize) -> Option<Vec<usize>> {
        let (at, n) = self.vector(i)?;
        (0..n).map(|k| Self::word(self.file, at + 4 * k)).collect()
    }

    fn tables(self, i: usize) -> Option<Vec<Self>> {
        let (at, n) = self.vector(i)?;
        (0..n)
            .map(|k| {
                let at = at + 4 * k;
                let at = at + Self::word(self.file, at)?;
                Some(Self { at, ..self })
            })
            .collect()
    }

    fn data(self, i: usize) -> Option<&'a [u8]> {
        let (at, n) = self.vector(i)?;
        self.file.get(at..at.checked_add(n)?)
    }
}

fn half(bits: u16) -> f32 {
    let sign = if bits >> 15 == 1 { -1.0 } else { 1.0 };
    let (exponent, fraction) = (i32::from(bits >> 10 & 31), f32::from(bits & 1023));
    sign * match exponent {
        0 => fraction * 2f32.powi(-24),
        _ => (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15),
    }
}

/// Reads the model (TensorFlow Lite schema version 3).
fn load(file: &[u8]) -> Option<Segmenter> {
    let model = Table::root(file)?;
    let codes: Vec<usize> = model
        .tables(1)?
        .iter()
        .map(|c| c.byte(0).max(c.int(3)))
        .collect();
    let graph = *model.tables(2)?.first()?;
    let buffers = model.tables(4)?;
    let tensors = graph.tables(0)?;
    let shape = |t: usize| tensors.get(t)?.ints(0);
    let mut constants: Vec<Vec<f32>> = vec![Vec::new(); tensors.len()];
    let mut steps = Vec::new();
    for operator in graph.tables(3)? {
        let inputs = operator.ints(1)?;
        let output = *operator.ints(2)?.first()?;
        let options = operator.table(4);
        let option = |i| options.map_or(0, |o| o.int(i));
        let constant = |i: usize| {
            let values = constants.get(*inputs.get(i)?)?;
            (!values.is_empty()).then(|| values.clone())
        };
        let mut reads = 1;
        let op = match codes.get(operator.int(0))? {
            // DEQUANTIZE: the weights are stored as half floats.
            6 => {
                let raw = buffers.get(tensors.get(inputs[0])?.int(2))?.data(0)?;
                let halves = raw.as_chunks::<2>().0;
                *constants.get_mut(output)? = halves
                    .iter()
                    .map(|&b| half(u16::from_le_bytes(b)))
                    .collect();
                continue;
            }
            3 => {
                let [oc, kh, kw, ic] = shape(inputs[1])?[..] else {
                    return None;
                };
                let (raw, bias) = (constant(1)?, constant(2)?);
                if raw.len() != oc * kh * kw * ic || bias.len() != oc {
                    return None;
                }
                let mut weights = vec![0.0; raw.len()];
                for (i, w) in raw.into_iter().enumerate() {
                    let (o, rest) = (i / (kh * kw * ic), i % (kh * kw * ic));
                    weights[rest * oc + o] = w;
                }
                Op::Conv {
                    stride: option(1),
                    weights,
                    kernel: (kh, kw),
                    bias,
                }
            }
            4 => {
                let [1, kh, kw, c] = shape(inputs[1])?[..] else {
                    return None;
                };
                let (weights, bias) = (constant(1)?, constant(2)?);
                if weights.len() != kh * kw * c || bias.len() != c {
                    return None;
                }
                Op::Depthwise {
                    stride: option(1),
                    weights,
                    kernel: (kh, kw),
                    bias,
                }
            }
            // The one custom operator: Convolution2DTransposeBias.
            32 => {
                let [1, 2, 2, c] = shape(inputs[1])?[..] else {
                    return None;
                };
                let (weights, bias) = (constant(1)?, *constant(2)?.first()?);
                if weights.len() != 4 * c {
                    return None;
                }
                Op::Upconv { weights, bias }
            }
            19 => Op::Relu,
            117 => Op::HardSwish,
            14 => Op::Sigmoid,
            1 => Op::Pool,
            23 => Op::Resize,
            code @ (0 | 18) => {
                reads = 2;
                if *code == 0 { Op::Add } else { Op::Mul }
            }
            _ => return None,
        };
        steps.push(Step {
            op,
            inputs: inputs.get(..reads)?.to_vec(),
            output,
        });
    }
    let mut last_use = vec![0; tensors.len()];
    for (i, step) in steps.iter().enumerate() {
        for &input in &step.inputs {
            *last_use.get_mut(input)? = i;
        }
    }
    let input = *graph.ints(1)?.first()?;
    let output = *graph.ints(2)?.first()?;
    (shape(input)? == [1, SIDE, SIDE, 3] && shape(output)? == [1, SIDE, SIDE, 1]).then_some(
        Segmenter {
            steps,
            last_use,
            input,
            output,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats() {
        for (bits, want) in [
            (0x3c00, 1.0),
            (0xc000, -2.0),
            (0x3555, 0.333_251_95),
            (1, 5.960_464_5e-8),
        ] {
            assert_eq!(half(bits), want);
        }
    }

    #[test]
    fn a_damaged_model_is_refused() {
        assert!(load(MODEL).is_some());
        assert!(load(&MODEL[..MODEL.len() / 2]).is_none());
        assert!(load(&[]).is_none());
    }

    /// The expected mask comes from MediaPipe itself; see `tests/data/README.md`.
    #[test]
    fn matches_mediapipe() {
        let rgb = image::load_from_memory(include_bytes!("../tests/data/person.png")).unwrap();
        let want =
            image::load_from_memory(include_bytes!("../tests/data/person-mask.png")).unwrap();
        let input = rgb
            .to_rgb8()
            .iter()
            .map(|&c| f32::from(c) / 255.0)
            .collect();
        let mask = Segmenter::new().unwrap().run(input);
        let want = want.to_luma8();
        let worst = mask
            .iter()
            .zip(want.iter())
            .map(|(got, &want)| (got - f32::from(want) / 255.0).abs())
            .fold(0.0, f32::max);
        let person = mask.iter().filter(|&&c| c > 0.5).count();
        assert!(worst < 0.02, "largest difference {worst}");
        assert!(person > SIDE * SIDE / 10, "{person} person pixels");
    }
}
