import {
  DUO_INNER_DISPLAY,
  DUO_OUTER_DISPLAY,
  DUO_POSTURE_FOLDED,
  computeDuoViewport,
} from '../model/DuoHostBridge';

export interface DuoStageMetrics {
  stageW: number;
  stageH: number;
  bootW: number;
  bootH: number;
  bootOuterR: number;
  bootHingeR: number;
}

@Component
export struct DuoShell {
  @Prop hingeAngle: number = 0;
  @Prop posture: number = DUO_POSTURE_FOLDED;
  @Prop showBezel: boolean = true;
  @Prop frameLandscape: boolean = false;
  @Prop initialContainerWidthVp: number = 428;
  @Prop initialContainerHeightVp: number = 926;
  @Prop firstFramePresented: boolean = false;
  @Prop bootPhaseText: string = '正在加载系统内核…';
  @Prop bootErrorText: string = '';
  @Prop elapsedText: string = '0 ms';

  @BuilderParam screenContent: () => void = this.defaultScreenContent;

  @State private containerWidthVp: number = 428;
  @State private containerHeightVp: number = 926;

  @Builder
  private defaultScreenContent() {}

  aboutToAppear(): void {
    if (this.initialContainerWidthVp > 0) {
      this.containerWidthVp = this.initialContainerWidthVp;
    }
    if (this.initialContainerHeightVp > 0) {
      this.containerHeightVp = this.initialContainerHeightVp;
    }
  }

  private computeMetrics(): DuoStageMetrics {
    const stageW = Math.max(160, this.containerWidthVp);
    const stageH = Math.max(200, this.containerHeightVp);
    const fitW = Math.max(120, stageW * 0.88);
    const fitH = Math.max(160, stageH * 0.88);
    const isFolded = this.hingeAngle <= 2;
    const targetW = isFolded ? DUO_OUTER_DISPLAY.width : DUO_INNER_DISPLAY.width;
    const targetH = isFolded ? DUO_OUTER_DISPLAY.height : DUO_INNER_DISPLAY.height;
    const bootFit = computeDuoViewport(fitW, fitH, targetW, targetH);
    const vpPerPt = bootFit.scale * 3;
    const bootOuterR = Math.max(16, Math.min(44, 55 * vpPerPt));
    const bootHingeR = isFolded ? Math.max(4, Math.min(10, 8 * vpPerPt)) : bootOuterR;
    return {
      stageW,
      stageH,
      bootW: bootFit.width,
      bootH: bootFit.height,
      bootOuterR,
      bootHingeR,
    };
  }

  @Builder
  private bootPlaceholder() {
    if (!this.firstFramePresented) {
      Stack({ alignContent: Alignment.Center }) {
        Column({ space: 12 }) {
          if (this.bootErrorText.length === 0) {
            LoadingProgress()
              .width(34)
              .height(34)
              .color('#FFFFFF')
            Text(this.bootPhaseText)
              .fontSize(13)
              .fontColor('#B8B9C4')
              .textAlign(TextAlign.Center)
              .padding({ left: 20, right: 20 })
            Text(this.elapsedText)
              .fontSize(11)
              .fontColor('#6E707D')
          } else {
            Text('iPhone Duo')
              .fontSize(18)
              .fontWeight(FontWeight.Medium)
              .fontColor('#FFFFFF')
            Text(this.bootErrorText)
              .fontSize(12)
              .fontColor('#FF6B6B')
              .textAlign(TextAlign.Center)
              .padding({ left: 20, right: 20 })
          }
        }
      }
      .width(this.computeMetrics().bootW)
      .height(this.computeMetrics().bootH)
      .backgroundColor('#050507')
      .borderRadius(this.showBezel
        ? {
            topLeft: this.computeMetrics().bootHingeR,
            bottomLeft: this.computeMetrics().bootHingeR,
            topRight: this.computeMetrics().bootOuterR,
            bottomRight: this.computeMetrics().bootOuterR,
          }
        : 0)
      .border(this.showBezel
        ? { width: 2.5, color: '#46484E' }
        : { width: 0, color: '#00000000' })
      .shadow({ radius: 32, color: '#AA000000', offsetX: 0, offsetY: 14 })
      .hitTestBehavior(HitTestMode.None)
    }
  }

  build() {
    // Clean full-viewport Xcode DeviceHub studio canvas (#1B1A23).
    // All iPhone Duo fold/unfold/angle controls live inside AssistiveTouchOverlay's submenu.
    Stack({ alignContent: Alignment.Center }) {
      Column()
        .width('100%')
        .height('100%')
        .backgroundColor('#1B1A23')

      this.screenContent()
      this.bootPlaceholder()
    }
    .width('100%')
    .height('100%')
    .backgroundColor('#1B1A23')
    .onAreaChange((_oldArea: Area, newArea: Area) => {
      const w = Number(newArea.width);
      const h = Number(newArea.height);
      if (w > 0 && h > 0) {
        this.containerWidthVp = w;
        this.containerHeightVp = h;
      }
    })
    .expandSafeArea([SafeAreaType.SYSTEM, SafeAreaType.CUTOUT],
      [SafeAreaEdge.TOP, SafeAreaEdge.BOTTOM, SafeAreaEdge.START, SafeAreaEdge.END])
  }
}
