<?php

declare(strict_types=1);

use Rector\Config\RectorConfig;
use Rector\Php55\Rector\String_\StringClassNameToClassConstantRector;
use Rector\Php80\Rector\Class_\ClassPropertyAssignToConstructorPromotionRector;
use Rector\Php81\Rector\Property\ReadOnlyPropertyRector;
use Rector\Set\ValueObject\SetList;
use Rector\ValueObject\PhpVersion;

// Upgrade guard: src/ must stay at PHP 8.2 idioms (composer floor is ^8.2).
return static function (RectorConfig $rectorConfig): void {
    $rectorConfig->paths([
        __DIR__.'/src',
    ]);
    $rectorConfig->autoloadPaths([
        __DIR__.'/vendor/autoload.php',
    ]);
    $rectorConfig->phpVersion(PhpVersion::PHP_82);
    $rectorConfig->sets([
        SetList::PHP_VERSION_BASED_SET,
    ]);
    // Horizon stays optional: event/connector class names must remain plain
    // strings (no use-import, no autoload trigger).
    // Constructor promotion skipped: promoted defaults are NOT applied when
    // the constructor is bypassed (Mockery partials) — declared defaults are.
    // ReadOnlyPropertyRector skipped: a declared readonly property with a
    // default value fatals on PHP 8.2 ("Readonly property ... cannot have
    // default value", verified on 8.2.31) and DOWN_TO_PHP_82 does not undo
    // it. ReadOnlyClassRector stays on: promoted defaults are constructor
    // parameter defaults, which PHP 8.2 accepts inside readonly classes
    // (verified on 8.2.31).
    $rectorConfig->skip([
        StringClassNameToClassConstantRector::class,
        ClassPropertyAssignToConstructorPromotionRector::class,
        ReadOnlyPropertyRector::class,
    ]);
};
