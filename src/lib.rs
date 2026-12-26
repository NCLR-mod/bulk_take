//! 长按整叠（bulk_take）：物品格上长按一下，把这一整叠拿到手上。
//!
//! 不拦截、不取消原有点击（短按还是原版的取一个/取一半），只是按住够久时补动作：
//! - 容器/背包界面（`inventory`）：补一次原版「左键拿整叠」，走原版菜单点击，整叠一次到手。
//! - 创造模式物品栏（`creative`）：原版点一下只给一个，长按后按原版创造模式发物品的规矩
//!   （`ServerboundSetCreativeModeSlot`）逐 tick 补量：能叠一叠的物品 0.4 秒后开始补、
//!   约 2 秒凑满一叠；护甲、武器这类只能叠 1 个的 0.1 秒就到手。每补一次播一次原版拾取音效。
//! 纯客户端，联机安全。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use mod_api::*;

/// 可堆叠物品：按住多少 tick 才算长按、开始补量（20 tick = 1 秒，8 tick ≈ 0.4 秒）。
const HOLD_STACKABLE: u64 = 8;
/// 只能叠一个的物品（护甲、武器、盾牌）不走长按：点一下就有一个进背包。
static SINGLE_TAP: Mutex<Option<ItemKey>> = Mutex::new(None);
/// 补量速度：每 tick 加 8 个“五分之一个”，平均每 tick 1.6 个 —— 40 tick（2 秒）凑满 64。
const RATE_STEP: u32 = 8;
const RATE_DIV: u32 = 5;

/// 一次按住。
struct Hold {
    /// 容器界面：要取整叠的槽位下标。
    slot: Option<usize>,
    /// 创造模式：锁定的物品（手指挪开也不换）。
    creative: Option<ItemKey>,
    start: u64,
    /// 这次按住要等够多少 tick 才动手。
    hold_ticks: u64,
    /// 这次已经补进去多少个。
    given: u32,
    acc: u32,
}

static HOLD: Mutex<Option<Hold>> = Mutex::new(None);
static TICKS: AtomicU64 = AtomicU64::new(0);
static SOUND_TICK: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Option<Hold>> {
    HOLD.lock().unwrap_or_else(|e| e.into_inner())
}

/// 在槽位方框里找指针落点，返回菜单里的槽位下标。
fn hit(boxes: &[Option<[f32; 4]>], x: f32, y: f32) -> Option<usize> {
    boxes.iter().enumerate().find_map(|(i, b)| {
        let [bx, by, bw, bh] = (*b)?;
        (x >= bx && x < bx + bw && y >= by && y < by + bh).then_some(i)
    })
}

fn local_menu(host: &dyn ClientHost) -> Option<MenuRef> {
    host.local_player()?.container_menu(host)
}

fn screen_is(host: &dyn ClientHost, want: &str) -> bool {
    host.observed_screen_id().is_some_and(|s| s.id == want)
}

/// 原版拾取音效（`entity.item.pickup`，音高像原版那样在 1.4~1.9 之间抖一点）。
fn pickup_sound(host: &dyn ClientHost) {
    let n = SOUND_TICK.fetch_add(1, Ordering::Relaxed);
    let pitch = 1.4 + (n % 6) as f32 * 0.1;
    let sound = SoundPlay::ui("minecraft:entity.item.pickup")
        .with_volume(0.2)
        .with_pitch(pitch);
    let _ = host.play_local_sound(&sound, 0);
}

/// 容器/背包界面：把这一格整叠拿到手上。
fn bulk_take(host: &mut dyn ClientHost, slot: usize) {
    let Some(menu) = local_menu(host) else { return };
    let Some(Some(want)) = menu.slot(host, slot) else { return };
    if let Some(c) = menu.carried(host).flatten() {
        let same = want.same_item(&c);
        if same && c.count() >= want.count() {
            return;
        }
        if !same {
            return;
        }
    }
    let sent = menu.click(
        host,
        &[MenuClick::Pickup {
            slot: Some(slot),
            button: MouseButton::Left,
        }],
    );
    if sent {
        pickup_sound(host);
    }
}

#[derive(Default)]
struct BulkTakeMod;

#[mod_api::horizon_mod]
impl Hooks for BulkTakeMod {
    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        if !matches!(event.button, 0 | 1) {
            return Flow::Continue;
        }
        let now = TICKS.load(Ordering::Relaxed);
        let id = event.screen.id;
        if id == "creative" {
            let Some(item) = host.screen_hovered_item() else { return Flow::Continue };
            let cap = host.max_stack_size(item).unwrap_or(64).max(1);
            if cap <= 1 {
                // 只能叠一个的东西：点一下就给一个进背包，不用按住等。
                *SINGLE_TAP.lock().unwrap_or_else(|e| e.into_inner()) = Some(item);
                *lock() = None;
                return Flow::Continue;
            }
            *lock() = Some(Hold {
                slot: None,
                creative: Some(item),
                start: now,
                hold_ticks: HOLD_STACKABLE,
                given: 0,
                acc: 0,
            });
            return Flow::Continue;
        }
        if id != "inventory" {
            return Flow::Continue;
        }
        let Some(menu) = local_menu(host) else { return Flow::Continue };
        let Some(boxes) = menu.slot_boxes(host) else { return Flow::Continue };
        let [mx, my] = event.screen.mouse;
        let Some(slot) = hit(&boxes, mx, my) else { return Flow::Continue };
        *lock() = Some(Hold {
            slot: Some(slot),
            creative: None,
            start: now,
            hold_ticks: HOLD_STACKABLE,
            given: 0,
            acc: 0,
        });
        Flow::Continue
    }

    fn screen_mouse_button_released_pre(
        &self,
        _host: &dyn ClientHost,
        _event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        // 抬手就结束这次按住；短按完全交给原版。
        *lock() = None;
        Flow::Continue
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        // 只能叠一个的物品：点一下的那一个，下一 tick 直接进背包。
        let tap = SINGLE_TAP.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(item) = tap {
            if screen_is(host, "creative") {
                let _ = host.give(item, 1);
                pickup_sound(host);
            }
        }
        let mut guard = lock();
        let Some(hold) = guard.as_mut() else { return };
        if now.wrapping_sub(hold.start) < hold.hold_ticks {
            return;
        }
        // 容器界面：整叠一次到手，做完就等抬手。
        if let Some(slot) = hold.slot {
            *guard = None;
            drop(guard);
            bulk_take(host, slot);
            return;
        }
        let Some(item) = hold.creative else {
            *guard = None;
            return;
        };
        if !screen_is(host, "creative") {
            *guard = None;
            return;
        }
        let cap = host.max_stack_size(item).unwrap_or(64).max(1);
        if hold.given >= cap {
            *guard = None;
            return;
        }
        // 节奏：攒够五分之几个才给，一开始先给一个免得看着没反应。
        hold.acc += RATE_STEP;
        let mut step = hold.acc / RATE_DIV;
        hold.acc %= RATE_DIV;
        if step == 0 && hold.given == 0 {
            step = 1;
        }
        let step = step.min(cap - hold.given);
        if step == 0 {
            *guard = None;
            return;
        }
        hold.given += step;
        let done = hold.given >= cap;
        drop(guard);
        let _ = host.give(item, step);
        pickup_sound(host);
        if done {
            *lock() = None;
        }
    }
}
