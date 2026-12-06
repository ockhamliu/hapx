import nativeEntry from 'libentry.so';

@Entry
@Component
struct Index {
  @State message: string = '2 + 3 = ?';

  aboutToAppear(): void {
    // ArkTS implements the formatter; Rust calls it from `add` to render text.
    nativeEntry.registerFormatter((value: number): string => `2 + 3 = ${value}`);
  }

  build() {
    Column() {
      Text(this.message)
        .fontSize(30)
        .onClick(() => {
          // ArkTS -> Rust (add), then Rust -> ArkTS (formatter), same tap.
          this.message = nativeEntry.add(2, 3);
        })
    }
      .width('100%').height('100%').justifyContent(FlexAlign.Center)
  }
}