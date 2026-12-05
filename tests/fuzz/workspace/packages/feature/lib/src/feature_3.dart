import 'package:core/core.dart';

/// Feature 3, built on [Model3].
class Feature3 {
  Feature3(this.model);

  final Model3 model;

  int run(int input) {
    final base = helper3(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe3(model);
}

Feature3 makeFeature3(int v) => Feature3(Model3(v));

var fooFeature = 1;
