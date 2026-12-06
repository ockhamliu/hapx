import { feature } from './feature';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(feature())
    }
  }
}
