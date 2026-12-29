import { WATCH_BAND_COLORS, WatchBandView, resolveWatchBandColor } from './WatchBandView';

@Component
export struct WatchShell {
  @Prop modelLabel: string = 'Apple Watch Series 9';
  @Prop firstFramePresented: boolean = false;
  @Prop bootPhaseText: string = '正在加载系统内核…';
  @Prop bootErrorText: string = '';
  @Prop elapsedText: string = '0 ms';

  onButtonEvent: (usagePage: number, usage: number, down: boolean) => void = () => {};
  onScrollEvent: (dx: number, dy: number) => void = () => {};
  onHaptic: (strong: boolean) => void = () => {};
  @BuilderParam screenContent: () => void = this.defaultScreenContent;

  @State private bandVisible: boolean = true;
  @State private bandColorIdx: number = 0;
  @State private crownOffset: number = 0;
  @State private crownPressed: boolean = false;
  @State private sideBtnPressed: boolean = false;
  @State private watchYaw: number = 0;
  @State private watchPitch: number = 0;

  private readonly crownGrooveIndices: number[] = [0, 1, 2, 3, 4, 5, 6];
  private crownLastY: number = 0;
  private crownDetentBucket: number = 0;
  private crownVelocity: number = 0;
  private crownCoastTimer: number = -1;
  private crownHoldTimer: number = -1;
  private crownReleaseTimer: number = -1;
  private crownLastTapUpMs: number = 0;
  private crownTurning: boolean = false;
  private crownHeld: boolean = false;
  private crownDownY: number = 0;
  private crownLastMoveMs: number = 0;
  private poseLastX: number = 0;
  private poseLastY: number = 0;
  private bgLastTapMs: number = 0;

  @Builder
  private defaultScreenContent() {}

  aboutToDisappear(): void {
    this.stopCrownCoasting();
    this.clearCrownHoldTimer();
    this.clearCrownReleaseTimer();
    if (this.crownPressed) {
      this.setCrownPressed(false);
    }
    if (this.sideBtnPressed) {
      this.sideBtnPressed = false;
      this.onButtonEvent(0x0C, 0x30, false);
    }
    this.crownHeld = false;
    this.crownTurning = false;
    this.crownLastTapUpMs = 0;
  }

  private stopCrownCoasting(): void {
    if (this.crownCoastTimer !== -1) {
      clearInterval(this.crownCoastTimer);
      this.crownCoastTimer = -1;
    }
    this.crownVelocity = 0;
  }

  private clearCrownHoldTimer(): void {
    if (this.crownHoldTimer !== -1) {
      clearTimeout(this.crownHoldTimer);
      this.crownHoldTimer = -1;
    }
  }

  private clearCrownReleaseTimer(): void {
    if (this.crownReleaseTimer !== -1) {
      clearTimeout(this.crownReleaseTimer);
      this.crownReleaseTimer = -1;
    }
  }

  private setCrownPressed(down: boolean): void {
    this.crownPressed = down;
    if (down) {
      this.onHaptic(true);
    }
    this.onButtonEvent(0x0C, 0x40, down);
  }

  private turnCrown(deltaVp: number): void {
    if (!Number.isFinite(deltaVp) || Math.abs(deltaVp) < 0.01) {
      return;
    }
    this.crownOffset += deltaVp / 5.0;
    const detentBucket = Math.floor(this.crownOffset / 2.2);
    if (detentBucket !== this.crownDetentBucket) {
      this.crownDetentBucket = detentBucket;
      this.onHaptic(false);
    }

    const scrollDelta = -deltaVp * 0.9;
    this.onScrollEvent(0, scrollDelta);
  }

  private startCrownCoasting(initialVelocityVpPerSec: number): void {
    this.stopCrownCoasting();
    if (Math.abs(initialVelocityVpPerSec) < 120) {
      return;
    }
    this.crownVelocity = Math.max(-1800, Math.min(1800, initialVelocityVpPerSec));
    this.crownCoastTimer = setInterval(() => {
      const stepVp = this.crownVelocity * 0.016;
      this.turnCrown(stepVp);
      this.crownVelocity *= 0.92;
      if (Math.abs(this.crownVelocity) < 35) {
        this.stopCrownCoasting();
      }
    }, 16);
  }

  private handleCrownTouch(event: TouchEvent): void {
    // The last finger can already have left touches on Up or Cancel.
    const touch = event.touches[0] ?? event.changedTouches[0];
    if (!touch && (event.type === TouchType.Down || event.type === TouchType.Move)) {
      return;
    }
    const y = touch ? touch.windowY : this.crownLastY;
    const now = Date.now();
    if (event.type === TouchType.Down) {
      this.stopCrownCoasting();
      this.clearCrownHoldTimer();
      let flushedPrevRelease = false;
      // If a previous quick tap's delayed release is still pending (rapid double-click),
      // flush its release cleanly so the second tap's press edge is never swallowed.
      if (this.crownReleaseTimer !== -1) {
        this.clearCrownReleaseTimer();
        this.setCrownPressed(false);
        flushedPrevRelease = true;
      }
      this.crownDownY = y;
      this.crownLastY = y;
      this.crownLastMoveMs = now;
      this.crownVelocity = 0;
      this.crownTurning = false;
      this.crownHeld = false;
      const isDoubleClickCandidate = (now - this.crownLastTapUpMs) <= 380;
      if (isDoubleClickCandidate) {
        this.crownLastTapUpMs = 0;
        this.crownHeld = true;
        if (flushedPrevRelease) {
          this.crownHoldTimer = setTimeout(() => {
            this.crownHoldTimer = -1;
            if (this.crownHeld) {
              this.setCrownPressed(true);
            }
          }, 18);
        } else {
          this.setCrownPressed(true);
        }
      } else {
        this.crownHoldTimer = setTimeout(() => {
          this.crownHoldTimer = -1;
          if (!this.crownTurning && !this.crownHeld) {
            this.crownHeld = true;
            this.setCrownPressed(true);
          }
        }, 220);
      }
    } else if (event.type === TouchType.Move) {
      const dy = y - this.crownLastY;
      const dt = Math.max(1, now - this.crownLastMoveMs);
      this.crownLastY = y;
      this.crownLastMoveMs = now;
      if (!this.crownTurning && !this.crownHeld && Math.abs(y - this.crownDownY) > 16) {
        this.crownTurning = true;
        this.clearCrownHoldTimer();
      }
      if (this.crownTurning) {
        this.crownVelocity = (dy * 1000.0) / dt;
        this.turnCrown(dy);
      }
    } else if (event.type === TouchType.Cancel) {
      this.clearCrownHoldTimer();
      this.crownLastTapUpMs = 0;
      this.crownTurning = false;
      this.crownHeld = false;
      if (this.crownPressed) {
        this.setCrownPressed(false);
      }
    } else if (event.type === TouchType.Up) {
      const pendingDelayedPress = this.crownHoldTimer !== -1 && this.crownHeld;
      this.clearCrownHoldTimer();
      if (this.crownHeld) {
        this.crownHeld = false;
        if (pendingDelayedPress) {
          this.setCrownPressed(true);
          this.crownReleaseTimer = setTimeout(() => {
            this.crownReleaseTimer = -1;
            this.setCrownPressed(false);
          }, 35);
        } else {
          this.setCrownPressed(false);
        }
      } else if (this.crownTurning) {
        if (event.type === TouchType.Up) {
          this.startCrownCoasting(this.crownVelocity);
        }
      } else if (event.type === TouchType.Up) {
        this.crownLastTapUpMs = now;
        this.clearCrownReleaseTimer();
        this.setCrownPressed(true);
        this.crownReleaseTimer = setTimeout(() => {
          this.crownReleaseTimer = -1;
          this.setCrownPressed(false);
        }, 40);
      }
      this.crownTurning = false;
    }
  }

  private handleSideButtonTouch(event: TouchEvent): void {
    if (event.type === TouchType.Down) {
      if (!this.sideBtnPressed) {
        this.sideBtnPressed = true;
        this.onHaptic(true);
        this.onButtonEvent(0x0C, 0x30, true);
      }
    } else if (event.type === TouchType.Up || event.type === TouchType.Cancel) {
      if (this.sideBtnPressed) {
        this.sideBtnPressed = false;
        this.onButtonEvent(0x0C, 0x30, false);
      }
    }
  }

  private resetPose(): void {
    animateTo({ duration: 300, curve: Curve.EaseOut }, () => {
      this.watchYaw = 0;
      this.watchPitch = 0;
    });
  }

  @Builder
  private watchBootOverlay() {
    if (!this.firstFramePresented) {
      Column({ space: 10 }) {
        if (this.bootErrorText.length === 0) {
          LoadingProgress()
            .width(30)
            .height(30)
            .color('#FFFFFF')
          Text(this.bootPhaseText)
            .fontSize(11.5)
            .fontColor('#B8B8C0')
            .textAlign(TextAlign.Center)
            .padding({ left: 16, right: 16 })
          Text(this.elapsedText)
            .fontSize(11)
            .fontColor('#6E6E77')
        } else {
          Text('系统模拟器')
            .fontSize(16)
            .fontWeight(FontWeight.Medium)
            .fontColor('#FFFFFF')
          Text(this.bootErrorText)
            .fontSize(11.5)
            .fontColor('#FF6B6B')
            .textAlign(TextAlign.Center)
            .padding({ left: 14, right: 14 })
        }
      }
      .hitTestBehavior(HitTestMode.None)
    }
  }

  build() {
    Stack({ alignContent: Alignment.Center }) {
      // Background gesture layer: drag to tilt watch in 3D, double-tap to straighten.
      Column()
        .width('100%')
        .height('100%')
        .backgroundColor('#090B10')
        .gesture(
          PanGesture({ direction: PanDirection.All, distance: 4 })
            .onActionStart((event: GestureEvent) => {
              this.poseLastX = event.offsetX;
              this.poseLastY = event.offsetY;
            })
            .onActionUpdate((event: GestureEvent) => {
              const dx = event.offsetX - this.poseLastX;
              const dy = event.offsetY - this.poseLastY;
              this.poseLastX = event.offsetX;
              this.poseLastY = event.offsetY;
              this.watchYaw = Math.max(-42, Math.min(42, this.watchYaw + dx * 0.35));
              this.watchPitch = Math.max(-38, Math.min(38, this.watchPitch - dy * 0.35));
            })
        )
        .onClick(() => {
          const now = Date.now();
          if (now - this.bgLastTapMs < 320 && (this.watchYaw !== 0 || this.watchPitch !== 0)) {
            this.resetPose();
          }
          this.bgLastTapMs = now;
        })

      Column() {
        Blank()

        Column() {
          // Upper Curved Sport Band
          if (this.bandVisible) {
            WatchBandView({
              placement: 'top',
              colorIdx: this.bandColorIdx,
            })
          }

          // Aluminum Case + Digital Crown + Side Button
          Stack({ alignContent: Alignment.Center }) {
            Stack({ alignContent: Alignment.Center }) {
              // Subtle 3D case depth shadow plate
              Column()
                .width(282)
                .height(337)
                .borderRadius(56)
                .backgroundColor('#16181E')
                .translate({ x: -this.watchYaw * 0.22, y: this.watchPitch * 0.22 })

              // Brushed Aluminum Watch Body Bezel
              Column() {
                Stack({ alignContent: Alignment.Center }) {
                  this.screenContent()
                  this.watchBootOverlay()
                }
                .width(248)
                .height(303)
                .borderRadius(42)
                .clip(true)
                .backgroundColor('#000000')
              }
              .width(280)
              .height(335)
              .borderRadius(56)
              .linearGradient({
                angle: 135,
                colors: [
                  ['#4A4E58', 0.0],
                  ['#2A2D34', 0.48],
                  ['#191B20', 1.0],
                ],
              })
              .border({ width: 2, color: '#686E7D' })
              .justifyContent(FlexAlign.Center)
              .shadow({ radius: 36, color: '#B3000000', offsetX: 0, offsetY: 18 })
            }
            .zIndex(2)

            // Right hardware controls: Digital Crown + Side Button (generous 44vp touch targets)
            Column({ space: 10 }) {
              // Digital Crown (scrollable with momentum + haptic detents + tap/double-tap/long-press)
              Row() {
                Column() {
                  Column({ space: 3 }) {
                    ForEach(this.crownGrooveIndices, (idx: number) => {
                      Row()
                        .width(16)
                        .height(2)
                        .borderRadius(1)
                        .backgroundColor(((idx + Math.round(this.crownOffset)) % 2 === 0) ? '#AEB4C2' : '#323640')
                    }, (idx: number) => `${idx}`)
                  }
                }
                .width(this.crownPressed ? 17 : 22)
                .height(62)
                .borderRadius({ topLeft: 2, bottomLeft: 2, topRight: 10, bottomRight: 10 })
                .linearGradient({
                  angle: 180,
                  colors: [
                    ['#1E2026', 0.0],
                    ['#6C7280', 0.32],
                    ['#8B91A0', 0.50],
                    ['#6C7280', 0.68],
                    ['#1E2026', 1.0],
                  ],
                })
                .border({ width: 1, color: '#7D8496' })
                .justifyContent(FlexAlign.Center)
              }
              .width(44)
              .height(74)
              .justifyContent(FlexAlign.Start)
              .alignItems(VerticalAlign.Center)
              .margin({ left: -2, top: 14 })
              .onTouch((event: TouchEvent) => this.handleCrownTouch(event))

              // Side Button (press/release Power / Control Center, generous 44vp hit target)
              Row() {
                Column()
                  .width(this.sideBtnPressed ? 5 : 9)
                  .height(68)
                  .borderRadius({ topLeft: 2, bottomLeft: 2, topRight: 5, bottomRight: 5 })
                  .linearGradient({
                    angle: 90,
                    colors: [
                      ['#2B2E36', 0.0],
                      [this.sideBtnPressed ? '#3A3E48' : '#636875', 1.0],
                    ],
                  })
                  .border({ width: 1, color: '#6E7485' })
              }
              .width(44)
              .height(80)
              .justifyContent(FlexAlign.Start)
              .alignItems(VerticalAlign.Center)
              .margin({ left: -2 })
              .onTouch((event: TouchEvent) => this.handleSideButtonTouch(event))
            }
            .height(335)
            .justifyContent(FlexAlign.Center)
            .alignItems(HorizontalAlign.Start)
            // Keep the 42vp button column out of the case/band centering calculation.
            .translate({ x: 282 / 2 + (44 - 2) / 2 })
          }
          .width('100%')
          .height(337)
          .zIndex(2)

          // Lower Curved Sport Band with Pin-and-Tuck Holes
          if (this.bandVisible) {
            WatchBandView({
              placement: 'bottom',
              colorIdx: this.bandColorIdx,
            })
          }
        }
        .alignItems(HorizontalAlign.Center)
        .rotate({ x: 0, y: 1, z: 0, angle: this.watchYaw, perspective: 800 })
        .rotate({ x: 1, y: 0, z: 0, angle: this.watchPitch, perspective: 800 })

        Blank()

        // Bottom Watch Controls Bar
        Row({ space: 10 }) {
          Text(this.modelLabel)
            .fontSize(12)
            .fontWeight(FontWeight.Medium)
            .fontColor('#C6CAD6')
          Button(this.bandVisible ? '隐藏表带' : '显示表带')
            .height(28)
            .fontSize(11.5)
            .fontColor('#FFFFFF')
            .backgroundColor('#252833')
            .borderRadius(9)
            .padding({ left: 10, right: 10 })
            .onClick(() => {
              this.bandVisible = !this.bandVisible;
              this.onHaptic(false);
            })
          if (this.bandVisible) {
            Button() {
              Row({ space: 6 }) {
                Row()
                  .width(12)
                  .height(12)
                  .borderRadius(6)
                  .backgroundColor(resolveWatchBandColor(this.bandColorIdx))
                  .border({ width: 1, color: '#88FFFFFF' })
                Text('换色')
                  .fontSize(11.5)
                  .fontColor('#FFFFFF')
              }
            }
            .height(28)
            .backgroundColor('#252833')
            .border({ width: 1, color: '#33FFFFFF' })
            .borderRadius(9)
            .padding({ left: 10, right: 10 })
            .onClick(() => {
              this.bandColorIdx = (this.bandColorIdx + 1) % WATCH_BAND_COLORS.length;
              this.onHaptic(false);
            })
          }
          if (this.watchYaw !== 0 || this.watchPitch !== 0) {
            Button('回正')
              .height(28)
              .fontSize(11.5)
              .fontColor('#FFFFFF')
              .backgroundColor('#313646')
              .borderRadius(9)
              .padding({ left: 10, right: 10 })
              .onClick(() => this.resetPose())
          }
        }
        .padding({ left: 14, right: 14, top: 8, bottom: 8 })
        .borderRadius(16)
        .backgroundColor('#161820')
        .border({ width: 1, color: '#26FFFFFF' })
        .margin({ bottom: 32 })
      }
      .width('100%')
      .height('100%')
      .alignItems(HorizontalAlign.Center)
    }
    .width('100%')
    .height('100%')
    .backgroundColor('#090B10')
    .expandSafeArea([SafeAreaType.SYSTEM, SafeAreaType.CUTOUT],
      [SafeAreaEdge.TOP, SafeAreaEdge.BOTTOM, SafeAreaEdge.START, SafeAreaEdge.END])
  }
}
