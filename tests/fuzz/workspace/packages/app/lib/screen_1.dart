import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen1 {
  const Screen1(this.title);

  final String title;

  int render(Feature1 feature) {
    final value = feature.run(1);
    if (value < 0) {
      return -value;
    }
    return value + Model1(value).compute(1);
  }
}

String title1() => makeFeature1(1).label();
