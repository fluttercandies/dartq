import 'package:core/core.dart';

/// Feature 4, built on [Model4].
class Feature4 {
  Feature4(this.model);

  final Model4 model;

  int run(int input) {
    final base = helper4(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe4(model);
}

Feature4 makeFeature4(int v) => Feature4(Model4(v));
