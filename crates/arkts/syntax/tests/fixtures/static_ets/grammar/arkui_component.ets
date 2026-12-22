@Entry
@Component
struct Sample {
  @Builder
  item(label: string) {
    Text(label)
  }

  build() {
    Column() {
      List({
        header: () => {
          this.item('Header')
        } as CustomBuilder,
      }) {
        ForEach(this.values, (value: string) => {
          Text(value)
        })
      }
    }
  }
}
