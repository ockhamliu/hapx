@Entry
@Component
struct Index {
  build() {
    Column() {
      Text('Hello HarmonyOS')
        .fontSize(24)
    }
    .width('100%')
    .height('100%')
  }
}