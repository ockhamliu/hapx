@Entry
@Component
struct Index {
  build() {
    Column() { Text('Hello HarmonyOS').fontSize(30) }
      .width('100%').height('100%').justifyContent(FlexAlign.Center)
  }
}
