import thing from 'some-lib';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(thing())
    }
  }
}
