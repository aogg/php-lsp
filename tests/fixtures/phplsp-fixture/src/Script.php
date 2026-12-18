<?php

namespace App;

use App\Greeter;

class_alias(\App\Legacy::class, 'Old\Legacy');

class Script
{
    public function run(): string
    {
        // rename 测试：把 Greeter 改名后这里/docblock/字符串三处都应同步
        $greeter = new Greeter();

        /** @var \App\Greeter $also */
        $also = new Greeter();
        $mark = 'App\Greeter';

        // class_alias 测试：Old\Legacy 应能跳到 App\Legacy
        $legacy = new \Old\Legacy();

        // @mixin 别名测试：$container->MixAlias 下的 featureA()
        $container = new Container();

        // 动态构造测试：$cls 为字符串赋值
        $cls = 'App\Farewell';
        $farewell = new $cls();

        return $greeter->hello('a') . $legacy->legacyMethod() . $container->featureA() . $farewell->bye();
    }
}
