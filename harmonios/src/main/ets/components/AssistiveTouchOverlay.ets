import { curves } from '@kit.ArkUI';
import {
  DUO_POSTURE_EXPANDED,
  DUO_POSTURE_FOLDED,
  DUO_POSTURE_HALF_FOLDED,
} from '../model/DuoHostBridge';
import { FpsOverlayHud } from './FpsOverlayHud';

@Component
export struct AssistiveTouchOverlay {
  @Prop isWatchMode: boolean = false;
  @Prop isDuoMode: boolean = false;
  @Prop duoHingeAngle: number = 0;
  @Prop duoPosture: number = DUO_POSTURE_FOLDED;
  @Prop duoShowBezel: boolean = true;
  @Prop hostViewportW: number = 400;
  @Prop hostViewportH: number = 840;

  onDispatchSwipe: (x0: number, y0: number, x1: number, y1: number, durationMs: number, holdEndMs?: number) => void =
    () => {};
  onDispatchButtonTap: (usagePage: number, usage: number, holdMs?: number) => void = () => {};
  onDispatchButtonState: (usagePage: number, usage: number, down: boolean) => void = () => {};
  onAnimateDuoHingeTo: (targetAngle: number, targetPosture?: number) => void = () => {};
  onSliderDuoHingeChange: (angle: number) => void = () => {};
  onToggleDuoShowBezel: (show: boolean) => void = () => {};
  onOpenInstaller: () => void = () => {};
  onHaptic: (strong: boolean) => void = () => {};
  onSamplePerf: () => string = () => '';
  onSampleStatus: () => string = () => '';

  @State private menuOpen: boolean = false;
  @State private duoSubmenuOpen: boolean = false;
  @State private ballIdle: boolean = true;
  @State private ballPressed: boolean = false;
  @State private ballX: number = -1;
  @State private ballY: number = 420;
  @State private muted: boolean = false;
  @State private fpsHudEnabled: boolean = false;

  private dragStartX: number = 0;
  private dragStartY: number = 0;
  private dragOrigX: number = 0;
  private dragOrigY: number = 0;
  private dragged: boolean = false;
  private idleTimer: number = -1;
  private homeTapTimer: number = -1;
  private menuOpenedAtMs: number = 0;

  aboutToDisappear(): void {
    this.clearTimers();
  }

  private clearTimers(): void {
    if (this.idleTimer !== -1) {
      clearTimeout(this.idleTimer);
      this.idleTimer = -1;
    }
    if (this.homeTapTimer !== -1) {
      clearTimeout(this.homeTapTimer);
      this.homeTapTimer = -1;
    }
  }

  private dispatchWatchCrownDoubleClick(): void {
    this.onDispatchButtonTap(0x0C, 0x40, 40);
    setTimeout(() => {
      this.onDispatchButtonTap(0x0C, 0x40, 40);
    }, 105);
  }

  private onHomeTap(): void {
    if (this.homeTapTimer !== -1) {
      clearTimeout(this.homeTapTimer);
      this.homeTapTimer = -1;
      this.closeMenu();
      if (this.isWatchMode) {
        this.dispatchWatchCrownDoubleClick();
      } else {
        this.onDispatchSwipe(0.50, 0.99, 0.50, 0.66, 220, 260);
      }
      return;
    }
    this.homeTapTimer = setTimeout(() => {
      this.homeTapTimer = -1;
      this.closeMenu();
      // Dual dispatch: real Home/Crown button (0x0C/0x40) + Home bar swipe on iOS
      // so fullscreen apps/games always exit reliably.
      this.onDispatchButtonTap(0x0C, 0x40, 50);
      if (!this.isWatchMode) {
        setTimeout(() => {
          this.onDispatchSwipe(0.50, 0.99, 0.50, 0.64, 150);
        }, 80);
      }
    }, 240);
  }

  private scheduleIdle(): void {
    this.clearTimers();
    if (this.menuOpen) {
      this.ballIdle = false;
      return;
    }
    this.idleTimer = setTimeout(() => {
      this.idleTimer = -1;
      if (!this.menuOpen) {
        animateTo({ duration: 280, curve: Curve.EaseOut }, () => {
          this.ballIdle = true;
        });
      }
    }, 3000);
  }

  private resolvedX(): number {
    const ballSize = 54;
    const edgeMargin = 8;
    const maxX = Math.max(edgeMargin, this.hostViewportW - ballSize - edgeMargin);
    if (this.ballX < 0) {
      return maxX;
    }
    return Math.max(edgeMargin, Math.min(maxX, this.ballX));
  }

  private resolvedY(): number {
    const ballSize = 54;
    const minY = 72;
    const maxY = Math.max(minY, this.hostViewportH - ballSize - 72);
    return Math.max(minY, Math.min(maxY, this.ballY));
  }

  private handleBallTouch(event: TouchEvent): void {
    if (!event.touches || event.touches.length === 0) {
      return;
    }
    const tx = event.touches[0].windowX;
    const ty = event.touches[0].windowY;
    if (event.type === TouchType.Down) {
      this.clearTimers();
      this.ballIdle = false;
      animateTo({ curve: curves.springMotion(0.28, 0.68) }, () => {
        this.ballPressed = true;
      });
      this.dragStartX = tx;
      this.dragStartY = ty;
      this.dragOrigX = this.resolvedX();
      this.dragOrigY = this.resolvedY();
      this.dragged = false;
    } else if (event.type === TouchType.Move) {
      const dx = tx - this.dragStartX;
      const dy = ty - this.dragStartY;
      if (!this.dragged && (Math.abs(dx) > 6 || Math.abs(dy) > 6)) {
        this.dragged = true;
      }
      if (this.dragged) {
        const ballSize = 54;
        const maxX = Math.max(8, this.hostViewportW - ballSize - 8);
        const maxY = Math.max(72, this.hostViewportH - ballSize - 72);
        this.ballX = Math.max(8, Math.min(maxX, this.dragOrigX + dx));
        this.ballY = Math.max(72, Math.min(maxY, this.dragOrigY + dy));
      }
    } else if (event.type === TouchType.Up || event.type === TouchType.Cancel) {
      animateTo({ curve: curves.springMotion(0.30, 0.72) }, () => {
        this.ballPressed = false;
      });
      if (this.dragged) {
        const ballSize = 54;
        const edgeMargin = 8;
        const maxX = Math.max(edgeMargin, this.hostViewportW - ballSize - edgeMargin);
        const snapRight = (this.resolvedX() + ballSize / 2) >= (this.hostViewportW / 2);
        animateTo({ curve: curves.springMotion(0.36, 0.78) }, () => {
          this.ballX = snapRight ? maxX : edgeMargin;
        });
        this.scheduleIdle();
      } else if (event.type === TouchType.Up) {
        this.onHaptic(false);
        this.menuOpenedAtMs = Date.now();
        animateTo({ curve: curves.springMotion(0.38, 0.84) }, () => {
          this.menuOpen = true;
          this.ballIdle = false;
        });
      }
      this.dragged = false;
    }
  }

  private closeMenu(): void {
    animateTo({ curve: curves.springMotion(0.36, 0.86) }, () => {
      this.menuOpen = false;
      this.duoSubmenuOpen = false;
    });
    this.scheduleIdle();
  }

  @Builder
  private menuCell(symbolRes: Resource, label: string, onTap: () => void, autoClose: boolean = true, active: boolean = false) {
    Column({ space: 7 }) {
      SymbolGlyph(symbolRes)
        .fontSize(31)
        .fontColor([active ? '#34D399' : '#F2F2F7'])
        .fontWeight(FontWeight.Regular)
      Text(label)
        .fontSize(12.5)
        .lineHeight(16)
        .fontColor(active ? '#6EE7B7' : '#EBEBF0')
        .textAlign(TextAlign.Center)
        .maxLines(2)
    }
    .layoutWeight(1)
    .height(78)
    .justifyContent(FlexAlign.Center)
    .alignItems(HorizontalAlign.Center)
    .borderRadius(16)
    .onClick(() => {
      // Prevent the tap that expanded the floating ball from clicking through
      // onto whichever menu cell lands under the finger.
      if (Date.now() - this.menuOpenedAtMs < 260) {
        return;
      }
      this.onHaptic(false);
      if (autoClose) {
        this.closeMenu();
      }
      onTap();
    })
  }

  build() {
    Stack({ alignContent: Alignment.TopStart }) {
      if (this.fpsHudEnabled) {
        FpsOverlayHud({
          hostViewportW: this.hostViewportW,
          hostViewportH: this.hostViewportH,
          onSamplePerf: () => this.onSamplePerf(),
          onSampleStatus: () => this.onSampleStatus(),
        })
      }

      // Transparent full-screen dismiss layer when expanded (keeps wallpaper vivid)
      if (this.menuOpen) {
        Column()
          .width('100%')
          .height('100%')
          .backgroundColor('#01000000')
          .zIndex(899)
          .onClick(() => {
            this.closeMenu();
          })
          .expandSafeArea([SafeAreaType.SYSTEM, SafeAreaType.CUTOUT],
            [SafeAreaEdge.TOP, SafeAreaEdge.BOTTOM, SafeAreaEdge.START, SafeAreaEdge.END])
      }

      // Single persistent morphing container: smoothly springs from the circular edge ball
      // into the centered 7-item frosted glass squircle panel (and back).
      Stack({ alignContent: Alignment.Center }) {
        // Collapsed circular floating ball visual
        Stack({ alignContent: Alignment.Center }) {
          Circle()
            .width(42)
            .height(42)
            .fill('#2BFFFFFF')
          Circle()
            .width(33)
            .height(33)
            .fill('#52FFFFFF')
          Circle()
            .width(24)
            .height(24)
            .fill('#EBFFFFFF')
        }
        .width(54)
        .height(54)
        .opacity(this.menuOpen ? 0 : 1)
        .hitTestBehavior(this.menuOpen ? HitTestMode.None : HitTestMode.Default)

        // Expanded menu: primary 3x3 grid or iPhone Duo secondary submenu
        if (this.isDuoMode && this.duoSubmenuOpen) {
          Column({ space: 12 }) {
            // Submenu header: Back · iPhone Duo · Live Angle
            Row() {
              Row({ space: 4 }) {
                SymbolGlyph($r('sys.symbol.chevron_backward'))
                  .fontSize(18)
                  .fontColor(['#EBEBF0'])
                Text('返回')
                  .fontSize(13)
                  .fontColor('#EBEBF0')
              }
              .padding({ left: 4, right: 8, top: 6, bottom: 6 })
              .borderRadius(12)
              .onClick(() => {
                this.onHaptic(false);
                animateTo({ curve: curves.springMotion(0.34, 0.84) }, () => {
                  this.duoSubmenuOpen = false;
                });
              })

              Blank()

              Text('iPhone Duo')
                .fontSize(14)
                .fontWeight(FontWeight.Medium)
                .fontColor('#FFFFFF')

              Blank()

              Text(`${Math.round(this.duoHingeAngle)}°`)
                .fontSize(12)
                .fontWeight(FontWeight.Medium)
                .fontColor('#93C5FD')
                .backgroundColor('#2A3B82F6')
                .borderRadius(999)
                .padding({ left: 8, right: 8, top: 3, bottom: 3 })
            }
            .width('100%')
            .alignItems(VerticalAlign.Center)

            // Posture presets: 闭合 (0°) · 半折 (90°) · 展开 (180°)
            Row({ space: 4 }) {
              this.menuCell(
                $r('sys.symbol.phone_1'),
                '闭合\n0°',
                () => {
                  this.onAnimateDuoHingeTo(0, DUO_POSTURE_FOLDED);
                },
                true,
                this.duoPosture === DUO_POSTURE_FOLDED && this.duoHingeAngle < 15
              )
              this.menuCell(
                $r('sys.symbol.aspect_ratio'),
                '半折\n90°',
                () => {
                  this.onAnimateDuoHingeTo(90, DUO_POSTURE_HALF_FOLDED);
                },
                true,
                this.duoPosture === DUO_POSTURE_HALF_FOLDED && Math.abs(this.duoHingeAngle - 90) < 20
              )
              this.menuCell(
                $r('sys.symbol.pad'),
                '展开\n180°',
                () => {
                  this.onAnimateDuoHingeTo(180, DUO_POSTURE_EXPANDED);
                },
                true,
                this.duoPosture === DUO_POSTURE_EXPANDED && this.duoHingeAngle > 165
              )
            }
            .width('100%')

            // Continuous hinge angle slider (0°..180°)
            Column({ space: 6 }) {
              Row() {
                Text('开合角度')
                  .fontSize(12)
                  .fontColor('#B8BAC4')
                Blank()
                Text(`${Math.round(this.duoHingeAngle)}°`)
                  .fontSize(12)
                  .fontWeight(FontWeight.Medium)
                  .fontColor('#FFFFFF')
              }
              .width('100%')
              .padding({ left: 4, right: 4 })

              Row({ space: 8 }) {
                Text('0°')
                  .fontSize(11)
                  .fontColor('#8E909C')
                Slider({
                  value: this.duoHingeAngle,
                  min: 0,
                  max: 180,
                  step: 1,
                  style: SliderStyle.OutSet,
                })
                  .layoutWeight(1)
                  .trackColor('#3AFFFFFF')
                  .selectedColor('#60A5FA')
                  .blockColor('#FFFFFF')
                  .onChange((value: number, _mode: SliderChangeMode) => {
                    this.onSliderDuoHingeChange(value);
                  })
                Text('180°')
                  .fontSize(11)
                  .fontColor('#8E909C')
              }
              .width('100%')
              .alignItems(VerticalAlign.Center)
            }
            .width('100%')
            .padding({ left: 8, right: 8, top: 8, bottom: 8 })
            .borderRadius(18)
            .backgroundColor('#1EFFFFFF')

            // Case / Bezel visibility toggle switch
            Row() {
              Text('显示外壳')
                .fontSize(13)
                .fontColor('#EBEBF0')
              Blank()
              Toggle({ type: ToggleType.Switch, isOn: this.duoShowBezel })
                .selectedColor('#34D399')
                .switchPointColor('#FFFFFF')
                .onChange((isOn: boolean) => {
                  this.onHaptic(false);
                  this.onToggleDuoShowBezel(isOn);
                })
            }
            .width('100%')
            .padding({ left: 12, right: 10, top: 6, bottom: 6 })
            .borderRadius(18)
            .backgroundColor('#1EFFFFFF')
            .alignItems(VerticalAlign.Center)
          }
          .width(286)
          .padding({ left: 16, right: 16, top: 16, bottom: 16 })
          .opacity(this.menuOpen ? 1 : 0)
          .scale({
            x: this.menuOpen ? 1.0 : 0.55,
            y: this.menuOpen ? 1.0 : 0.55,
          })
          .hitTestBehavior(this.menuOpen ? HitTestMode.Default : HitTestMode.None)
        } else {
          Column({ space: 10 }) {
            // Top row: 通知中心 · 帧率显示 · 控制中心
            Row() {
              this.menuCell($r('sys.symbol.bell_fill'), '通知\n中心', () => {
                this.onDispatchSwipe(0.28, 0.02, 0.28, 0.68, 200);
              })
              this.menuCell($r('sys.symbol.average_speed'), this.fpsHudEnabled ? '关闭\n帧率' : '帧率\n显示', () => {
                this.fpsHudEnabled = !this.fpsHudEnabled;
              }, true, this.fpsHudEnabled)
              this.menuCell($r('sys.symbol.slider_horizontal_2'), '控制\n中心', () => {
                if (this.isWatchMode) {
                  this.onDispatchButtonTap(0x0C, 0x30, 60);
                } else {
                  this.onDispatchSwipe(0.88, 0.02, 0.88, 0.44, 180);
                }
              })
            }
            .width('100%')

            // Middle row: 聚焦搜索 · (iPhone Duo submenu on Duo, else empty center) · App 切换器
            Row() {
              this.menuCell($r('sys.symbol.magnifyingglass'), '聚焦搜索', () => {
                this.onDispatchSwipe(0.50, 0.35, 0.50, 0.68, 180);
              })
              if (this.isDuoMode) {
                this.menuCell(
                  $r('sys.symbol.pad'),
                  'iPhone\nDuo',
                  () => {
                    animateTo({ curve: curves.springMotion(0.34, 0.84) }, () => {
                      this.duoSubmenuOpen = true;
                    });
                  },
                  false,
                  this.duoHingeAngle > 2
                )
              } else {
                Column()
                  .layoutWeight(1)
                  .height(78)
              }
              this.menuCell($r('sys.symbol.rectangle_on_rectangle'), 'App 切换器', () => {
                if (this.isWatchMode) {
                  this.dispatchWatchCrownDoubleClick();
                } else {
                  this.onDispatchSwipe(0.50, 0.99, 0.50, 0.66, 220, 260);
                }
              })
            }
            .width('100%')

            // Bottom row: 静音 · 主屏幕 · 果易通
            Row() {
              this.menuCell(
                this.muted ? $r('sys.symbol.speaker_slash') : $r('sys.symbol.speaker_wave_2'),
                this.muted ? '取消静音' : '静音',
                () => {
                  this.muted = !this.muted;
                  this.onDispatchButtonState(0x0B, 0x2E, this.muted);
                }
              )
              this.menuCell($r('sys.symbol.circle_inset_filled'), '主屏幕', () => {
                this.onHomeTap();
              }, false)
              this.menuCell($r('sys.symbol.gearshape'), '果易通', () => {
                this.onOpenInstaller();
              })
            }
            .width('100%')
          }
          .width(286)
          .padding({ left: 16, right: 16, top: 20, bottom: 20 })
          .opacity(this.menuOpen ? 1 : 0)
          .scale({
            x: this.menuOpen ? 1.0 : 0.55,
            y: this.menuOpen ? 1.0 : 0.55,
          })
          .hitTestBehavior(this.menuOpen ? HitTestMode.Default : HitTestMode.None)
        }
      }
      .width(this.menuOpen ? 286 : 54)
      .height(this.menuOpen ? ((this.isDuoMode && this.duoSubmenuOpen) ? 344 : 288) : 54)
      .clip(true)
      .borderRadius(this.menuOpen ? 42 : 27)
      .backgroundColor(this.menuOpen ? '#381A1C24' : '#451C1C1E')
      .backgroundBlurStyle(BlurStyle.Thin, {
        colorMode: ThemeColorMode.DARK,
        adaptiveColor: AdaptiveColor.DEFAULT,
        scale: 1.0,
      })
      .border({ width: 0.75, color: this.menuOpen ? '#2BFFFFFF' : '#38FFFFFF' })
      .shadow({
        radius: this.menuOpen ? 28 : 16,
        color: this.menuOpen ? '#50000000' : '#55000000',
        offsetX: 0,
        offsetY: this.menuOpen ? 10 : 4,
      })
      .scale({
        x: (!this.menuOpen && this.ballPressed) ? 1.15 : 1.0,
        y: (!this.menuOpen && this.ballPressed) ? 1.15 : 1.0,
      })
      .opacity(this.menuOpen ? 1.0 : (this.ballIdle ? 0.42 : 0.96))
      .position({
        x: this.menuOpen
          ? Math.max(8, (this.hostViewportW - 286) / 2)
          : this.resolvedX(),
        y: this.menuOpen
          ? Math.max(72, (this.hostViewportH - ((this.isDuoMode && this.duoSubmenuOpen) ? 344 : 288)) / 2)
          : this.resolvedY(),
      })
      .zIndex(950)
      .onTouch((event: TouchEvent) => {
        if (!this.menuOpen) {
          this.handleBallTouch(event);
        }
      })
    }
    .width('100%')
    .height('100%')
    .hitTestBehavior(HitTestMode.None)
    .zIndex(950)
  }
}
