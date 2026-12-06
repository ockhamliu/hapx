import { fromB } from './b';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(fromB())
    }
  }
}
