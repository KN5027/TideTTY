//! Closed-form critical damping. Retargeting preserves instantaneous velocity.
#[derive(Clone, Copy)]
pub struct Spring {
    at: f64,
    from: f64,
    speed: f64,
    goal: f64,
    omega: f64,
}
impl Spring {
    pub fn new(x: f64, response: f64) -> Self {
        Self {
            at: 0.,
            from: x,
            speed: 0.,
            goal: x,
            omega: std::f64::consts::TAU / response,
        }
    }
    pub fn sample(&self, now: f64) -> (f64, f64) {
        let t = (now - self.at).max(0.);
        let d = self.from - self.goal;
        let b = self.speed + self.omega * d;
        let decay = (-self.omega * t).exp();
        (
            self.goal + (d + b * t) * decay,
            (self.speed - self.omega * b * t) * decay,
        )
    }
    pub fn go(&mut self, to: f64, now: f64, instant: bool) {
        let (x, v) = self.sample(now);
        self.at = now;
        self.from = if instant { to } else { x };
        self.speed = if instant { 0. } else { v };
        self.goal = to;
    }
    pub fn value(&self, t: f64) -> f32 {
        let (x, v) = self.sample(t);
        if (x - self.goal).abs() < 0.001 && v.abs() < 0.02 {
            self.goal as f32
        } else {
            x.clamp(0., 1.) as f32
        }
    }
    pub fn running(&self, t: f64) -> bool {
        self.value(t) != self.goal as f32
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverses_in_place() {
        let mut s = Spring::new(1., 0.2);
        s.go(0., 0., false);
        let a = s.sample(0.05);
        s.go(1., 0.05, false);
        let b = s.sample(0.05);
        assert!((a.0 - b.0).abs() < 1e-10 && (a.1 - b.1).abs() < 1e-10);
        assert_eq!(s.value(1.), 1.);
    }
    #[test]
    fn refresh_rate_independent() {
        let mut s = Spring::new(0., 0.24);
        s.go(1., 0., false);
        assert_eq!(s.value(6. / 60.), s.value(12. / 120.));
        assert!(!s.running(1.));
        s.go(0., 1., true);
        assert_eq!(s.value(1.), 0.);
    }
}
