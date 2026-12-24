import {
  formatBytes,
  formatEta,
  formatSpeed,
  IpswDownloadSnapshot
} from '../model/IpswDownloader';

/**
 * Compact separate banner shown when another firmware (e.g. iOS while viewing watchOS)
 * is actively downloading or paused in the background.
 */
@Component
export struct IpswOtherDownloadBanner {
  @Prop dlSnap: IpswDownloadSnapshot;
  onPause: () => void = () => {};
  onResume: () => void = () => {};
  onCancel: () => void = () => {};

  build() {
    Column({ space: 6 }) {
      Row({ space: 8 }) {
        SymbolGlyph($r('sys.symbol.arrow_down_circle'))
          .fontSize(15)
          .fontColor([$r('sys.color.ohos_id_color_emphasize')])
        Column({ space: 1 }) {
          Text(`其他固件下载任务 · ${this.dlSnap.fileName}`)
            .fontSize(12)
            .fontWeight(FontWeight.Medium)
            .fontColor($r('app.color.text_primary'))
            .maxLines(1)
            .textOverflow({ overflow: TextOverflow.Ellipsis })
          Text(
            this.dlSnap.phase === 'downloading'
              ? `${this.dlSnap.progress}% · ${formatSpeed(this.dlSnap.speedBytesPerSec)} · ${formatEta(this.dlSnap.etaSeconds)}`
              : `${this.dlSnap.progress}% · ${this.dlSnap.statusText}`
          )
            .fontSize(11)
            .fontColor($r('app.color.text_secondary'))
            .maxLines(1)
            .textOverflow({ overflow: TextOverflow.Ellipsis })
        }
        .alignItems(HorizontalAlign.Start)
        .layoutWeight(1)

        if (this.dlSnap.phase === 'downloading' || this.dlSnap.phase === 'probing') {
          Button('暂停')
            .height(26)
            .fontSize(11.5)
            .fontColor($r('app.color.text_primary'))
            .backgroundColor($r('app.color.inset_background'))
            .borderRadius(8)
            .padding({ left: 10, right: 10 })
            .onClick(() => this.onPause())
        } else if (this.dlSnap.phase === 'paused' || this.dlSnap.phase === 'error') {
          Button('继续')
            .height(26)
            .fontSize(11.5)
            .fontColor('#FFFFFF')
            .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
            .borderRadius(8)
            .padding({ left: 10, right: 10 })
            .onClick(() => this.onResume())
        }
        Button('取消')
          .height(26)
          .fontSize(11.5)
          .fontColor($r('app.color.status_danger'))
          .backgroundColor($r('app.color.inset_background'))
          .borderRadius(8)
          .padding({ left: 10, right: 10 })
          .onClick(() => this.onCancel())
      }
      .width('100%')
      .alignItems(VerticalAlign.Center)

      Progress({ value: this.dlSnap.progress, total: 100, type: ProgressType.Linear })
        .width('100%')
        .height(4)
        .color($r('sys.color.ohos_id_color_emphasize'))
        .backgroundColor($r('app.color.inset_background'))
    }
    .width('100%')
    .padding(12)
    .backgroundColor($r('app.color.card_background'))
    .borderRadius(16)
    .border({ width: 0.5, color: $r('app.color.border_subtle') })
    .margin({ bottom: 4 })
  }
}

/**
 * Inline download progress panel rendered inside the firmware card when the active
 * download URL matches the currently selected firmware.
 */
@Component
export struct IpswDownloadProgressCard {
  @Prop dlSnap: IpswDownloadSnapshot;
  @Prop installEnabled: boolean = false;
  @Prop isInstalled: boolean = false;
  onPause: () => void = () => {};
  onResume: () => void = () => {};
  onCancel: () => void = () => {};
  onInstall: () => void = () => {};
  onDelete: () => void = () => {};

  build() {
    if (this.dlSnap.phase === 'completed' && this.isInstalled) {
      Row({ space: 10 }) {
        Column({ space: 2 }) {
          Text('已下载固件')
            .fontSize(12.5)
            .fontWeight(FontWeight.Medium)
            .fontColor($r('app.color.text_primary'))
          Text(formatBytes(this.dlSnap.totalBytes))
            .fontSize(11)
            .fontColor($r('app.color.text_secondary'))
        }
        .alignItems(HorizontalAlign.Start)
        .layoutWeight(1)

        Button('重新安装')
          .height(34)
          .fontSize(13)
          .fontWeight(FontWeight.Medium)
          .fontColor($r('app.color.text_primary'))
          .backgroundColor($r('app.color.card_background'))
          .border({ width: 0.75, color: $r('app.color.border_subtle') })
          .borderRadius(9)
          .padding({ left: 14, right: 14 })
          .enabled(this.installEnabled)
          .onClick(() => this.onInstall())

        Button() {
          SymbolGlyph($r('sys.symbol.trash'))
            .fontSize(16)
            .fontColor([$r('app.color.status_danger')])
        }
          .width(34)
          .height(34)
          .borderRadius(9)
          .backgroundColor($r('app.color.card_background'))
          .border({ width: 0.75, color: $r('app.color.border_subtle') })
          .onClick(() => this.onDelete())
      }
      .width('100%')
      .padding(12)
      .alignItems(VerticalAlign.Center)
      .backgroundColor($r('app.color.inset_background'))
      .borderRadius(14)
    } else {
      Column({ space: 8 }) {
      Row({ space: 8 }) {
        Text(this.dlSnap.statusText)
          .fontSize(12.5)
          .fontWeight(FontWeight.Medium)
          .fontColor(
            this.dlSnap.phase === 'error'
              ? $r('app.color.status_danger')
              : (this.dlSnap.phase === 'completed'
                ? $r('app.color.status_success')
                : $r('app.color.text_primary'))
          )
          .maxLines(2)
          .textOverflow({ overflow: TextOverflow.Ellipsis })
          .layoutWeight(1)
        if (this.dlSnap.bgActive) {
          Text('后台保活中')
            .fontSize(10.5)
            .fontColor($r('sys.color.ohos_id_color_emphasize'))
            .padding({ left: 6, right: 6, top: 2, bottom: 2 })
            .backgroundColor($r('app.color.card_background'))
            .borderRadius(6)
        }
      }
      .width('100%')

      Progress({
        value: this.dlSnap.progress,
        total: 100,
        type: ProgressType.Linear
      })
        .width('100%')
        .height(6)
        .color(
          this.dlSnap.phase === 'completed'
            ? $r('app.color.status_success')
            : (this.dlSnap.phase === 'error'
              ? $r('app.color.status_danger')
              : $r('sys.color.ohos_id_color_emphasize'))
        )
        .backgroundColor($r('app.color.card_background'))

      Row() {
        Text(`${formatBytes(this.dlSnap.downloadedBytes)} / ${this.dlSnap.totalBytes > 0 ? formatBytes(this.dlSnap.totalBytes) : '--'} (${this.dlSnap.progress}%)`)
          .fontSize(11.5)
          .fontColor($r('app.color.text_secondary'))
          .layoutWeight(1)
        if (this.dlSnap.phase === 'downloading') {
          Text(`${formatSpeed(this.dlSnap.speedBytesPerSec)} · ${formatEta(this.dlSnap.etaSeconds)}`)
            .fontSize(11.5)
            .fontWeight(FontWeight.Medium)
            .fontColor($r('sys.color.ohos_id_color_emphasize'))
        }
      }
      .width('100%')

      Row({ space: 8 }) {
        if (this.dlSnap.phase === 'downloading' || this.dlSnap.phase === 'probing') {
          Text(`连接 ${this.dlSnap.activeConnections}/${this.dlSnap.connections}`)
            .fontSize(11)
            .fontColor($r('app.color.text_secondary'))
            .layoutWeight(1)
          Button('暂停')
            .height(32)
            .fontSize(12.5)
            .fontColor($r('app.color.text_primary'))
            .backgroundColor($r('app.color.card_background'))
            .borderRadius(9)
            .padding({ left: 14, right: 14 })
            .onClick(() => this.onPause())
          Button('取消')
            .height(32)
            .fontSize(12.5)
            .fontColor($r('app.color.status_danger'))
            .backgroundColor($r('app.color.card_background'))
            .borderRadius(9)
            .padding({ left: 14, right: 14 })
            .onClick(() => this.onCancel())
        } else if (this.dlSnap.phase === 'paused' || this.dlSnap.phase === 'error') {
          Text(`已保存断点 · ${this.dlSnap.connections} 连接`)
            .fontSize(11)
            .fontColor($r('app.color.text_secondary'))
            .layoutWeight(1)
          Button('继续下载')
            .height(32)
            .fontSize(12.5)
            .fontWeight(FontWeight.Medium)
            .fontColor('#FFFFFF')
            .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
            .borderRadius(9)
            .padding({ left: 14, right: 14 })
            .onClick(() => this.onResume())
          Button('取消')
            .height(32)
            .fontSize(12.5)
            .fontColor($r('app.color.status_danger'))
            .backgroundColor($r('app.color.card_background'))
            .borderRadius(9)
            .padding({ left: 14, right: 14 })
            .onClick(() => this.onCancel())
        } else if (this.dlSnap.phase === 'completed' && this.dlSnap.verified) {
          Text('完整性校验通过')
            .fontSize(11.5)
            .fontColor($r('app.color.status_success'))
            .layoutWeight(1)
          Button('立即安装')
            .height(34)
            .fontSize(13)
            .fontWeight(FontWeight.Medium)
            .fontColor('#FFFFFF')
            .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
            .borderRadius(9)
            .padding({ left: 16, right: 16 })
            .enabled(this.installEnabled)
            .onClick(() => this.onInstall())
        }
      }
      .width('100%')
      .alignItems(VerticalAlign.Center)
    }
    .width('100%')
    .padding(12)
    .backgroundColor($r('app.color.inset_background'))
    .borderRadius(14)
    }
  }
}

/**
 * Connection-count selector and primary start button shown before downloading
 * the currently selected firmware.
 */
@Component
export struct IpswDownloadStartControls {
  @Prop connections: number = 4;
  @Prop startEnabled: boolean = true;
  @Prop otherBusy: boolean = false;
  @Prop otherFileName: string = '';
  @Prop otherProgress: number = 0;
  onSelectConnections: (count: number) => void = () => {};
  onStart: () => void = () => {};

  build() {
    Column({ space: 10 }) {
      Column({ space: 6 }) {
        Row({ space: 6 }) {
          Text('下载连接数')
            .fontSize(12.5)
            .fontWeight(FontWeight.Medium)
            .fontColor($r('app.color.text_primary'))
            .layoutWeight(1)
          ForEach([1, 2, 4, 8], (cnt: number) => {
            Button(`${cnt}`)
              .height(26)
              .fontSize(12)
              .fontWeight(this.connections === cnt ? FontWeight.Bold : FontWeight.Normal)
              .fontColor(this.connections === cnt ? '#FFFFFF' : $r('app.color.text_primary'))
              .backgroundColor(
                this.connections === cnt
                  ? $r('sys.color.ohos_id_color_emphasize')
                  : $r('app.color.card_background')
              )
              .borderRadius(8)
              .padding({ left: 10, right: 10 })
              .onClick(() => this.onSelectConnections(cnt))
          })
        }
        .width('100%')
        Text('多连接分段下载支持断点续传、后台保活与系统通知；完成后自动校验文件大小与 ZIP 结构，默认 4 连接。')
          .fontSize(11)
          .lineHeight(16)
          .fontColor($r('app.color.text_secondary'))
          .width('100%')
      }
      .width('100%')
      .padding(11)
      .backgroundColor($r('app.color.inset_background'))
      .borderRadius(12)

      Button() {
        Row({ space: 7 }) {
          SymbolGlyph($r('sys.symbol.arrow_down_circle'))
            .fontSize(16)
            .fontColor(['#FFFFFF'])
          Text('下载')
            .fontSize(14.5)
            .fontWeight(FontWeight.Medium)
            .fontColor('#FFFFFF')
        }
      }
        .width('100%')
        .height(44)
        .borderRadius(12)
        .backgroundColor($r('sys.color.ohos_id_color_emphasize'))
        .enabled(this.startEnabled)
        .opacity(this.startEnabled ? 1 : 0.45)
        .onClick(() => this.onStart())

      if (this.otherBusy) {
        Text(`当前有其他固件正在下载（${this.otherFileName} · ${this.otherProgress}%），请先暂停或等待完成。`)
          .fontSize(11)
          .lineHeight(16)
          .fontColor($r('app.color.status_warning'))
          .width('100%')
      }
    }
    .width('100%')
  }
}
