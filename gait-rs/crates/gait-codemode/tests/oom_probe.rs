use gait_codemode::{ApiSurface, CapabilityHost, HostError, Limits};
use serde_json::{json, Value};

struct Big(usize);
#[async_trait::async_trait]
impl CapabilityHost for Big {
    async fn call(&self, _: &str, _: &str, _: Value) -> Result<Value, HostError> {
        Ok(json!({ "text": "x".repeat(self.0) }))
    }
}

async fn run(label: &str, src: &str, host: &dyn CapabilityHost) {
    let t = std::time::Instant::now();
    let r = gait_codemode::run(src, ApiSurface::default(), host, Limits::default()).await;
    let shown = match &r {
        Ok(v) => format!("OK {}", v.to_string().chars().take(80).collect::<String>()),
        Err(e) => format!("ERR {e:?}"),
    };
    eprintln!("PROBE {label}: {shown} ({} ms)", t.elapsed().as_millis());
}

#[tokio::test(flavor = "multi_thread")]
async fn probe() {
    run("alloc-forever", "const a=[]; while(true){ a.push(new Array(100000).fill(1)); } ", &Big(1)).await;
    run("string-double", "let s='x'.repeat(1<<20); while(true){ s = s + s; }", &Big(1)).await;
    for mb in [1usize, 8, 20, 40, 100] {
        run(&format!("host-returns-{mb}MB"), "const r = await gait.s.t({}); return r.text.length;", &Big(mb << 20)).await;
    }
}

#[tokio::test]
async fn cold_start() {
    for i in 0..3 {
        run(&format!("trivial-{i}"), "return 1;", &Big(1)).await;
    }
}
