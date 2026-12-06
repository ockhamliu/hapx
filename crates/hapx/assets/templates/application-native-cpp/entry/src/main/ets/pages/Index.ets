import testNapi from 'libentry.so';

@Entry
@Component
struct Index {
  @State message: string = '2 + 3 = ?';

  build() {
    Column() {
      Text(this.message)
        .fontSize(30)
        .onClick(() => {
          this.message = `2 + 3 = ${testNapi.add(2, 3)}`;
        })
    }
      .width('100%').height('100%').justifyContent(FlexAlign.Center)
  }
}
