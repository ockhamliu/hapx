@Entry
@Component
struct Index {
  @State count: number = 0

  build() {
    Column({ space: 12 }) {
      Text('Counter: ' + this.count).fontSize(24).fontWeight(FontWeight.Bold).fontColor('#333333')
      Row() {
        Button('Add').onClick(() => {
          this.count++
        })
        Button('Reset').onClick(() => {
          this.count = 0
        })
      }.width('100%').justifyContent(FlexAlign.Center).margin({ top: 16 })
    }
    .width('100%')
    .height('100%')
    .padding(24)
  }
}
