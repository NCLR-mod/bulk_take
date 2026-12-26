//! 长按整叠（bulk_take）：物品格上长按一下，把这一整叠一次拿到手上。
//!
//! 不拦截、不取消任何原有点击：短按还是原来的取一个/取一半；按住超过 400 毫秒才补动作。
//! - 容器/背包界面（`inventory`）：补一次原版「左键拿整叠」，走原版菜单点击，整叠一次到手。
//! - 创造模式物品栏（`creative`）：原版点一下只给一个，长按后按原版创造模式发物品的规矩
//!   （`ServerboundSetCreativeModeSlot`）每 tick 补 1 到 2 个，约 2 秒凑满一整叠；护甲、
//!   武器这类只能叠 1 个的物品按住到手即停。
//! 纯客户端，联机安全。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use mod_api::*;

/// 按住多少 tick 才算长按、开始补量（20 tick = 1 秒，这里 8 tick ≈ 400 毫秒）。
const HOLD_TICKS: u64 = 8;
/// 补量速度：每 tick 加 8 个“五分之一个”，也就是平均每 tick 1.6 个 ——
/// 40 tick（2 秒）凑满 64 个。
const RATE_STEP: u32 = 8;
const RATE_DIV: u32 = 5;

/// 一次按住：补哪个界面、容器的槽位下标、创造模式锁定的物品、进度。
struct Hold {
    slot: Option<usize>,
    creative: Option<ItemKey>,
    start: u64,
    given: u32,
    acc: u32,
}

static HOLD: Mutex<Option<Hold>> = Mutex::new(None);
static TICKS: AtomicU64 = AtomicU64::new(0);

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

/// 容器/背包界面：把这一格整叠拿到手上。
fn bulk_take(host: &mut dyn ClientHost, slot: usize) {
    let Some(menu) = local_menu(host) else { return };
    // 槽里得真有东西（外层 None 表示槽位不存在或菜单失效）。
    let Some(Some(want)) = menu.slot(host, slot) else { return };
    if let Some(c) = menu.carried(host).flatten() {
        let same = want.same_item(&c);
        // 手上已经是同类的整叠了，不再动它。
        if same && c.count() >= want.count() {
            return;
        }
        // 手上有别的物品时不抢，免得把手上这叠换进箱子。
        if !same {
            return;
        }
    }
    let _ = menu.click(
        host,
        &[MenuClick::Pickup {
            slot: Some(slot),
            button: MouseButton::Left,
        }],
    );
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
            // 创造模式物品栏：指到哪个物品格就直接问主机，不用自己算格子坐标。
            let Some(item) = host.screen_hovered_item() else { return Flow::Continue };
            *lock() = Some(Hold {
                slot: None,
                creative: Some(item),
                start: now,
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
        // 抬手就结束这次按住，短按什么都不做。
        *lock() = None;
        Flow::Continue
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        let mut guard = lock();
        let Some(hold) = guard.as_mut() else { return };
        if now.wrapping_sub(hold.start) < HOLD_TICKS {
            return;
        }
        // 容器界面：整叠一次到手，做完就等抬手。
        if let Some(slot) = hold.slot {
            *guard = None;
            drop(guard);
            bulk_take(host, slot);
            return;
        }
        // 创造模式：按节奏一点点补，够一整叠就停。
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
        hold.acc += RATE_STEP;
        let mut step = hold.acc / RATE_DIV;
        hold.acc %= RATE_DIV;
        // 一开始就至少补一个，否则慢节奏下看着像没反应。
        if step == 0 && hold.given == 0 {
            step = 1;
        }
        let step = step.min(cap - hold.given);
        let done = hold.given + step >= cap;
        hold.given += step;
        drop(guard);
        if step > 0 {
            let _ = host.give(item, step);
        }
        if done {
            *lock() = None;
        }
    }
}
