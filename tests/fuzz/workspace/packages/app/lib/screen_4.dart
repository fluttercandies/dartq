import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen4 {
  const Screen4(this.title);

  final String title;

  int render(Feature4 feature) {
    final value = feature.run(4);
    if (value < 0) {
      return -value;
    }
    return value + Model4(value).compute(1);
  }
}

String title4() => makeFeature4(4).label();
