@Builder
function title(label: string) {
  Text(label)
}

@Extend(Text)
function emphasized() {
  .fontSize(16)
}

@Styles
function cardStyle() {
  .width(100)
}
