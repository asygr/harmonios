@Component
export struct EnvGridCell {
  @Prop title: ResourceStr = '';
  @Prop detail: ResourceStr = '';
  @Prop ok: boolean = false;
  @Prop actionLabel: ResourceStr = '';
  @Prop canUpdate: boolean = false;
  onUpdate: () => void = () => {};

  build() {
    Row({ space: 12 }) {
      Stack({ alignContent: Alignment.Center }) {
        SymbolGlyph(this.ok ? $r('sys.symbol.checkmark_circle_fill') : $r('sys.symbol.exclamationmark_circle_fill'))
          .fontSize(17)
          .fontColor([this.ok ? $r('app.color.status_success') : $r('app.color.status_warning')])
      }
      .width(34)
      .height(34)
      .borderRadius(10)
      .backgroundColor(this.ok ? '#1A34C759' : '#1AFF9500')

      Column({ space: 2 }) {
        Text(this.title)
          .fontSize(14.5)
          .fontWeight(FontWeight.Medium)
          .fontColor($r('app.color.text_primary'))
          .maxLines(1)
          .textOverflow({ overflow: TextOverflow.Ellipsis })
        Text(this.detail)
          .fontSize(11.5)
          .fontColor($r('app.color.text_secondary'))
          .maxLines(1)
          .textOverflow({ overflow: TextOverflow.Ellipsis })
      }
      .alignItems(HorizontalAlign.Start)
      .layoutWeight(1)

      Button(this.actionLabel)
        .height(28)
        .fontSize(12)
        .fontWeight(FontWeight.Medium)
        .fontColor(this.canUpdate ? $r('sys.color.ohos_id_color_emphasize') : $r('app.color.text_secondary'))
        .backgroundColor($r('app.color.inset_background'))
        .borderRadius(14)
        .padding({ left: 12, right: 12 })
        .enabled(this.canUpdate)
        .opacity(this.canUpdate ? 1 : 0.45)
        .onClick(() => this.onUpdate())
    }
    .width('100%')
    .padding({ left: 14, right: 14, top: 11, bottom: 11 })
    .alignItems(VerticalAlign.Center)
  }
}
