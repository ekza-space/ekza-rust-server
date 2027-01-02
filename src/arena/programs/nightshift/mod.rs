//! Pier 09. The only client input is intent, never a position, clock, hit or score.
mod physics;
use super::{Factory, Outcome, Program};
use physics::{cover, forward, hit, Pos};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) const FACTORY: Factory = Factory {
    team_size: 2,
    tick_hz: 30,
    create: || Box::new(Match::new()),
};
const HZ: u32 = FACTORY.tick_hz;
const DT: f32 = 1. / HZ as f32;
const ROUND: u32 = 105 * HZ;
const HOLD: u32 = 3 * HZ;
const MAG: [u8; 2] = [30, 5];
const RELOAD: [u32; 2] = [51, 71];
const FIRE: [u32; 2] = [4, 35];
const EYE: f32 = 1.64;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    seq: u32,
    yaw: f32,
    pitch: f32,
    walk: f32,
    strafe: f32,
    aim: bool,
    sprint: bool,
    fire: bool,
    weapon: usize,
    #[serde(default)]
    jump: bool,
    #[serde(default)]
    load: bool,
    #[serde(default)]
    toss: bool,
}
impl Intent {
    fn valid(&self) -> bool {
        self.weapon < 2
            && self.walk.abs() <= 1.001
            && self.strafe.abs() <= 1.001
            && self.yaw.abs() <= 7.
            && self.pitch.abs() <= 1.251
    }
}
#[derive(Serialize)]
struct Player {
    #[serde(flatten)]
    pos: Pos,
    yaw: f32,
    pitch: f32,
    hp: u8,
    weapon: usize,
    mag: [u8; 2],
    reserve: [u8; 2],
    grenades: u8,
    reload: u32,
    cooldown: u32,
    swap: u32,
    throwing: u32,
    kills: u16,
    #[serde(skip)]
    lift: f32,
    #[serde(skip)]
    last: Intent,
    #[serde(skip)]
    age: u32,
    #[serde(skip)]
    tap: bool,
    #[serde(skip)]
    kick: f32,
}
impl Player {
    fn spawn(slot: usize, attack: usize, kills: u16) -> Self {
        let sign = if slot % 2 == 0 { -1. } else { 1. };
        let south = slot / 2 == attack;
        Self {
            pos: Pos {
                x: sign * if south { 2. } else { 2.65 },
                y: EYE,
                z: if south { 19. } else { -16. },
            },
            yaw: if south { 0. } else { std::f32::consts::PI },
            pitch: -0.018,
            hp: 100,
            weapon: 0,
            mag: MAG,
            reserve: [90, 20],
            grenades: 2,
            reload: 0,
            cooldown: 0,
            swap: 0,
            throwing: 0,
            kills,
            lift: 0.,
            last: Intent::default(),
            age: 99,
            tap: false,
            kick: 0.,
        }
    }
    fn receive(&mut self, mut input: Intent) {
        if !input.valid() || input.seq <= self.last.seq {
            return;
        }
        self.tap |= input.fire;
        input.jump |= self.last.jump;
        input.toss |= self.last.toss;
        input.load |= self.last.load;
        self.last = input;
        self.age = 0;
    }
    fn step(&mut self) -> (bool, bool) {
        if self.hp == 0 {
            return (false, false);
        }
        for n in [&mut self.cooldown, &mut self.swap, &mut self.throwing] {
            *n = n.saturating_sub(1);
        }
        self.kick = (self.kick - 3.2 * DT).max(0.);
        if self.reload > 0 {
            self.reload -= 1;
            if self.reload == 0 {
                let w = self.weapon;
                let n = (MAG[w] - self.mag[w]).min(self.reserve[w]);
                self.reserve[w] -= n;
                self.mag[w] += n;
            }
        }
        self.age += 1;
        let fresh = self.age <= 9;
        let cmd = &mut self.last;
        if fresh {
            self.yaw = cmd.yaw;
            self.pitch = cmd.pitch;
            let speed = if cmd.aim {
                2.35
            } else if cmd.sprint {
                7.3
            } else {
                4.65
            } * DT
                / cmd.walk.hypot(cmd.strafe).max(1.);
            let (s, c) = self.yaw.sin_cos();
            self.pos.slide(
                (s * cmd.walk + c * cmd.strafe) * speed,
                (-c * cmd.walk + s * cmd.strafe) * speed,
            );
            if std::mem::take(&mut cmd.jump) && self.pos.y <= EYE {
                self.lift = 4.8;
            }
            if cmd.weapon != self.weapon && self.throwing == 0 {
                self.weapon = cmd.weapon;
                self.swap = 8;
                self.cooldown = self.cooldown.max(8);
                self.reload = 0;
            }
        }
        self.lift -= 14. * DT;
        self.pos.y = (self.pos.y + self.lift * DT).max(EYE);
        if self.pos.y == EYE {
            self.lift = 0.;
        }
        let toss = std::mem::take(&mut cmd.toss);
        let load = std::mem::take(&mut cmd.load);
        let fire = std::mem::take(&mut self.tap) || cmd.fire;
        if !fresh || self.swap + self.reload + self.throwing != 0 {
            return (false, false);
        }
        if toss && self.grenades > 0 {
            self.grenades -= 1;
            self.throwing = 21;
            return (false, true);
        }
        let w = self.weapon;
        if (load || fire && self.mag[w] == 0) && self.mag[w] < MAG[w] && self.reserve[w] > 0 {
            self.reload = RELOAD[w];
        }
        if fire && self.mag[w] > 0 && self.cooldown + self.reload == 0 {
            self.mag[w] -= 1;
            self.cooldown = FIRE[w];
            return (true, false);
        }
        (false, false)
    }
}
#[derive(Serialize)]
struct Bomb {
    #[serde(flatten)]
    pos: Pos,
    #[serde(skip)]
    velocity: Pos,
    #[serde(skip)]
    owner: usize,
    fuse: f32,
}
impl Bomb {
    fn step(&mut self) {
        let p = &mut self.pos;
        let v = &mut self.velocity;
        v.y -= 14. * DT;
        if physics::blocked(p.x + v.x * DT, p.z, 0.09, p.y - 0.07) {
            v.x *= -0.43
        } else {
            p.x += v.x * DT;
        }
        if physics::blocked(p.x, p.z + v.z * DT, 0.09, p.y - 0.07) {
            v.z *= -0.43
        } else {
            p.z += v.z * DT;
        }
        let floor = physics::floor(*p);
        p.y += v.y * DT;
        if p.y < floor {
            p.y = floor;
            v.y = v.y.abs() * 0.34;
            v.x *= 0.72;
            v.z *= 0.72;
        }
        self.fuse -= DT;
    }
}
struct Match {
    round: u8,
    score: [u8; 2],
    attack: usize,
    countdown: u32,
    ticks: u32,
    capture: u32,
    players: [Player; 4],
    bombs: Vec<Bomb>,
    effects: Vec<Value>,
    previous: Option<(usize, &'static str)>,
}
impl Match {
    fn new() -> Self {
        Self {
            round: 1,
            score: [0, 0],
            attack: 0,
            countdown: 4 * HZ,
            ticks: 0,
            capture: 0,
            players: std::array::from_fn(|i| Player::spawn(i, 0, 0)),
            bombs: vec![],
            effects: vec![],
            previous: None,
        }
    }
    fn damage(&mut self, owner: usize, id: usize, n: u8, head: bool) {
        let p = &mut self.players[id];
        if p.hp == 0 || n == 0 {
            return;
        }
        p.hp = p.hp.saturating_sub(n);
        let down = p.hp == 0;
        if down && owner != id {
            self.players[owner].kills += 1;
        }
        self.effects
            .push(json!({"type":"hit","by":owner,"id":id,"down":down,"head":head}));
    }
    fn shot(&mut self, by: usize) {
        let p = &mut self.players[by];
        let origin = p.pos;
        let w = p.weapon;
        let spread = if p.last.aim {
            0.0007
        } else if w == 1 {
            0.016
        } else {
            0.0025
        } + 0.006 * (p.kick + p.last.walk.hypot(p.last.strafe).min(1.));
        let rand = || (rand::random::<f32>() - 0.5) * spread;
        let v = forward(p.yaw + rand(), p.pitch + rand());
        p.kick = (p.kick + if w == 1 { 1.4 } else { 0.54 }).min(2.);
        let mut nearest = cover(origin, v);
        let mut target = None;
        for (i, t) in self.players.iter().enumerate() {
            if t.hp == 0 || i / 2 == by / 2 {
                continue;
            }
            let head = hit(
                origin,
                v,
                Pos {
                    y: t.pos.y + 0.04,
                    ..t.pos
                },
                [0.21, 0.21, 0.215],
            );
            let body = hit(
                origin,
                v,
                Pos {
                    y: t.pos.y - 0.9,
                    ..t.pos
                },
                [0.38, 0.74, 0.265],
            );
            if head.min(body) < nearest {
                target = Some((i, head < body));
                nearest = head.min(body);
            }
        }
        if let Some((id, head)) = target {
            self.damage(by, id, if head || w == 1 { 120 } else { 35 }, head);
        }
        self.effects.push(json!({"type":"shot","by":by,"from":origin,"to":origin.offset(v,nearest.min(100.)),"hit":target.is_some()}));
    }
    fn ordnance(&mut self) {
        for i in (0..self.bombs.len()).rev() {
            self.bombs[i].step();
            if self.bombs[i].fuse > 0. {
                continue;
            }
            let g = self.bombs.swap_remove(i);
            self.effects
                .push(json!({"type":"blast","by":g.owner,"from":g.pos}));
            for j in 0..4 {
                if j != g.owner && j / 2 == g.owner / 2 {
                    continue;
                }
                let p = self.players[j].pos;
                let d = g.pos.dist(p.x, p.z);
                if d < 6.7 && physics::visible(g.pos, Pos { y: p.y - 0.49, ..p }) {
                    let scale = if j == g.owner { 0.7 } else { 1. };
                    self.damage(
                        g.owner,
                        j,
                        (((6.7 - d) * 36.).min(145.) * scale).round() as u8,
                        false,
                    );
                }
            }
        }
    }
    fn win(&mut self, team: usize, reason: &'static str) -> Option<Outcome> {
        self.score[team] += 1;
        if self.score[team] >= 2 {
            return Some(Outcome {
                winner: team,
                reason,
                score: self.score,
            });
        }
        self.previous = Some((team, reason));
        self.round += 1;
        self.attack = 1 - self.attack;
        self.ticks = 0;
        self.capture = 0;
        self.countdown = 5 * HZ;
        self.players =
            std::array::from_fn(|i| Player::spawn(i, self.attack, self.players[i].kills));
        self.bombs.clear();
        self.effects.clear();
        None
    }
}
impl Program for Match {
    fn input(&mut self, slot: usize, payload: Value) {
        if self.countdown == 0 {
            if let Ok(cmd) = serde_json::from_value(payload) {
                self.players[slot].receive(cmd)
            }
        }
    }
    fn idle(&mut self, slot: usize) {
        let p = &mut self.players[slot];
        p.last = Intent::default();
        p.age = 99;
        p.tap = false;
    }
    fn step(&mut self) -> Option<Outcome> {
        if self.countdown > 0 {
            self.countdown -= 1;
            return None;
        }
        self.ticks += 1;
        let mut firing = [false; 4];
        for (i, p) in self.players.iter_mut().enumerate() {
            let (shot, toss) = p.step();
            firing[i] = shot;
            if toss {
                let v = forward(p.yaw, p.pitch + 0.21);
                self.bombs.push(Bomb {
                    owner: i,
                    pos: p.pos,
                    velocity: Pos {
                        x: v.x * 14.,
                        y: v.y * 14. + 1.55,
                        z: v.z * 14.,
                    },
                    fuse: 1.68,
                });
            }
        }
        // Apply commands from the same tick before deciding the objective.
        for (id, shot) in firing.into_iter().enumerate() {
            if shot {
                self.shot(id)
            }
        }
        self.ordnance();
        let alive = |team: usize| {
            self.players[team * 2..team * 2 + 2]
                .iter()
                .filter(|p| p.hp > 0)
        };
        let defense = 1 - self.attack;
        if alive(self.attack).next().is_none() {
            return self.win(defense, "clear");
        }
        if alive(defense).next().is_none() {
            return self.win(self.attack, "clear");
        }
        let on_site = |p: &Player| p.pos.dist(0., -16.) < 2.75;
        if alive(self.attack).any(on_site) && !alive(defense).any(on_site) {
            self.capture += 1
        } else {
            self.capture = 0
        }
        if self.capture >= HOLD {
            return self.win(self.attack, "link");
        }
        if self.ticks >= ROUND {
            return self.win(defense, "time");
        }
        None
    }
    fn forfeit(&mut self, slot: usize) -> Outcome {
        let winner = 1 - slot / 2;
        self.score[winner] = 2;
        Outcome {
            winner,
            reason: "left",
            score: self.score,
        }
    }
    fn frame(&mut self) -> Value {
        json!({
            "round": self.round, "score": self.score, "attack": self.attack,
            "seconds": (ROUND - self.ticks) as f32 * DT, "countdown": self.countdown.div_ceil(HZ),
            "capture": self.capture as f32 * DT, "previous": self.previous, "players": self.players,
            "bombs": self.bombs, "effects": std::mem::take(&mut self.effects)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn playing() -> Match {
        let mut m = Match::new();
        m.countdown = 0;
        m
    }
    fn intent(seq: u32) -> Intent {
        Intent {
            seq,
            walk: 1.,
            fire: true,
            ..Default::default()
        }
    }
    #[test]
    fn invalid_inputs_do_not_move_or_set_score() {
        let mut m = playing();
        for slot in 0..4 {
            let p = m.players[slot].pos;
            assert!(!physics::blocked(p.x, p.z, 0.36, 0.))
        }
        m.input(
            0,
            json!({"seq":7,"weapon":2,"hp":1000,"x":1e9,"score":[2,0]}),
        );
        m.players[0].receive(Intent {
            walk: 7.,
            ..intent(1)
        });
        m.step();
        assert_eq!(m.players[0].mag, MAG);
        m.players[0].receive(intent(3));
        m.players[0].receive(Intent {
            walk: -1.,
            ..intent(2)
        });
        for _ in 0..30 {
            m.step();
        }
        let p = &m.players[0];
        assert_eq!(p.mag[0], 27);
        assert!((p.pos.z - (19. - 4.65 * 9. * DT)).abs() < 0.01);
        assert_eq!(m.score, [0, 0]);
    }
    #[test]
    fn firearms_respect_cover_and_teams() {
        let mut m = playing();
        for (p, z) in m.players.iter_mut().zip([4., 3., -4., -5.]) {
            p.pos = Pos { x: 0., y: EYE, z };
        }
        // Aim level so random spread after recoil cannot cross the head/body boundary.
        m.players[0].pitch = 0.;
        m.shot(0);
        assert_eq!(m.players[2].hp, 100);
        for p in &mut m.players {
            p.pos.x = -5.;
        }
        m.shot(0);
        assert_eq!(m.players[1].hp, 100);
        assert_eq!(m.players[2].hp, 0);
        assert_eq!(m.players[3].hp, 100);
        assert_eq!(m.players[0].kills, 1);
    }
    #[test]
    fn contested_link_resets_then_changes_sides_and_best_of_three_finishes() {
        let mut m = playing();
        m.players[0].pos = Pos {
            x: 0.,
            y: EYE,
            z: -15.,
        };
        for _ in 0..HOLD {
            m.step();
        }
        assert_eq!(m.capture, 0);
        m.players[2].pos.z = -11.;
        m.players[3].pos.z = -11.;
        for _ in 1..HOLD {
            m.step();
        }
        assert_eq!(m.score, [0, 0]);
        m.step();
        assert_eq!(m.score, [1, 0]);
        assert_eq!(m.attack, 1);
        assert_eq!(m.round, 2);
        assert_eq!(m.players[2].pos.z, 19.);
        m.input(2, json!({"seq":1,"fire":true}));
        for _ in 0..5 * HZ {
            m.step();
        }
        assert_eq!(m.players[2].mag, MAG);
        m.players[0].hp = 0;
        m.players[1].hp = 0;
        m.step();
        assert_eq!(m.score, [1, 1]);
        m.countdown = 0;
        m.ticks = ROUND - 1;
        let end = m.step().unwrap();
        assert_eq!((end.winner, end.score, end.reason), (1, [1, 2], "time"));
    }
    #[test]
    fn grenade_stock_reload_and_untrusted_weapon() {
        let mut m = playing();
        let p = &mut m.players[0];
        p.receive(Intent {
            weapon: 22,
            ..intent(1)
        });
        m.step();
        assert_eq!(m.players[0].weapon, 0);
        m.players[0].mag[0] = 10;
        m.players[0].receive(Intent {
            load: true,
            seq: 1,
            ..Default::default()
        });
        for _ in 0..=RELOAD[0] {
            m.step();
        }
        assert_eq!(m.players[0].mag, MAG);
        assert_eq!(m.players[0].reserve[0], 70);
        m.players[0].receive(Intent {
            toss: true,
            seq: 2,
            ..Default::default()
        });
        m.step();
        assert_eq!(m.bombs.len(), 1);
        assert_eq!(m.players[0].grenades, 1);
        for _ in 0..2 * HZ {
            m.step();
        }
        assert!(m.bombs.is_empty());
    }
}
